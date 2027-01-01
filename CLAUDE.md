# Claude Code Guidelines

## Meta

- **Name**: the product is shown as **Agent Session Pilot** (ASP), formerly Agents Sleep Preventer. Technical names stay as they were, so updates, permissions and installs keep working: the bundle id `com.charlontank.agents-sleep-preventer`, `AgentsSleepPreventer.app`, the DMG and asset names, the data and log folders, the Windows shortcut file and hook script header (`# Agents Sleep Preventer Windows`), the GitHub repo and the Homebrew cask token.

- **Keep this file updated**: When you add new scripts, processes, or important patterns, update this CLAUDE.md file so future sessions have accurate context.

## Code Quality

- NEVER use `_variable` patterns to silence unused variable warnings. This indicates bad design or legacy code. If a variable is unused, remove the logic that produces it entirely. We NEVER want legacy code.

## Testing / Clean Install

Before testing a new build, run the Rust cleanup task to ensure a fresh state:

```bash
cargo xtask clean
```

Optional: keep Whisper models (~500 MB) and whisper-cli:

```bash
cargo xtask clean --keep-model
```

Default workflow after any code change:

```bash
cargo xtask complete-test --skip-notarize --keep-model
```

This cleans the system, builds the DMG, and opens it so the new app can be installed and launched.
When I make any installation-related change, I will run `cargo xtask complete-test --skip-notarize --keep-model` immediately after so you can test without waiting.
If you want to run xtask without password prompts, see `SUDOERS_SETUP.md`.

This removes:
- App from /Applications
- App data, logs, caches (optionally keeping models)
- LaunchAgents
- Claude Code hooks
- ASP-owned Codex hooks from `~/.codex/hooks.json`
- Sudoers config
- TCC permissions (Input Monitoring, Microphone, Accessibility)
- Whisper CLI + models (Homebrew paths and /tmp build), unless `--keep-model`

## Dev scripts (Rust only)

- `cargo xtask complete-test --skip-notarize` (clean system, build DMG, open it)
- `cargo xtask complete-test --skip-notarize --keep-model` (same but keeps models + whisper-cli)
- `cargo xtask build-dmg --skip-notarize` (local DMG build only)
- `cargo xtask replace-app --open` (rebuild + replace /Applications app)
- `cargo xtask release X.Y.Z` (bump, build DMG, notarize, generate signed appcast)
- `cargo xtask release X.Y.Z --upload` (only after committing/pushing the version bump; creates/updates GitHub release, marks it latest, uploads DMG + appcast, verifies Sparkle feed)

## Uninstall

- `asp uninstall` removes app data by default; use `-k`/`--keep-model` to preserve Whisper models (~500 MB).
- `asp install` configures Claude Code hooks in `~/.claude/settings.json` and Codex hooks in `~/.codex/hooks.json`; it also enables `hooks = true` in `~/.codex/config.toml`.

## Release Process

To publish a new version:

1. `cargo xtask release X.Y.Z` (bumps `Cargo.toml`, `Cargo.lock`, `Info.plist`, `README.md`, builds signed DMG, notarizes, generates signed appcast)
2. Review the generated app locally.
3. Commit and push the version bump/release changes.
4. `cargo xtask release X.Y.Z --upload` (requires a clean pushed HEAD; creates or updates `vX.Y.Z`, marks it latest, uploads the DMG and `appcast.xml`, verifies the release assets and latest Sparkle feed)
5. Bump the Homebrew cask: `$(brew --repository charlontank/tap)/Casks/agents-sleep-preventer.rb` (`version` + `sha256` of the DMG from `shasum -a 256`), `brew style` it, commit and push the tap.

Without the build Mac, the Release workflow (`.github/workflows/release.yml`, macOS runner) replaces steps 1–4:

1. `cargo xtask bump X.Y.Z` (runs on any OS), add `release-notes/X.Y.Z.md`, commit and push on main.
2. `gh workflow run release.yml -f version=X.Y.Z` builds, signs and notarizes only. The DMG and `appcast.xml` stay in the run as the `AgentsSleepPreventer-macos` artifact, so check them first.
3. `gh workflow run release.yml -f version=X.Y.Z -f publish=true` publishes. It rebuilds and tests Windows and Linux on that commit (`workflow_call`), then runs `cargo xtask release X.Y.Z --upload` on the macOS runner.
4. Step 5 above, with the DMG's sha256 taken from the release asset.

The keys are repository secrets, set from the build Mac's keychain on 04/12/2026:
- signing: the Developer ID Application identity in `MACOS_CERTIFICATE_P12` (base64) and `MACOS_CERTIFICATE_PASSWORD`;
- notarization: the App Store Connect API key in `NOTARY_API_KEY_P8`, `NOTARY_API_KEY_ID` and `NOTARY_API_ISSUER_ID`, which xtask reads as `NOTARY_KEY_PATH`, `NOTARY_KEY_ID` and `NOTARY_ISSUER_ID` instead of the `notary` profile;
- appcast: the Sparkle private key in `SPARKLE_ED_PRIVATE_KEY`, which xtask reads from the file in `SPARKLE_KEY_FILE` instead of the keychain.

**IMPORTANT**: Minimum macOS is `MACOS_DEPLOYMENT_TARGET` in xtask (14.0) = `LSMinimumSystemVersion` in Info.plist; keep them equal. swiftc gets `-target arm64-apple-macos14.0`, cmake `CMAKE_OSX_DEPLOYMENT_TARGET`, cargo/cc `MACOSX_DEPLOYMENT_TARGET`. Without them every tool defaults to the build machine's macOS (5.0.7–5.2.0 shipped requiring macOS 27). `verify_deployment_target` fails the build if any bundled binary's `minos` is higher. whisper.cpp needs ≥ 13.3 (new Accelerate `cblas_sgemm`). whisper-cli is built in `/tmp/whisper.cpp/build-portable` with `GGML_NATIVE=OFF` + `-march=armv8.4-a+dotprod+fp16` (M1 baseline), never `-mcpu=native` of the build Mac.

**IMPORTANT**: The app icon source is `AppIcon.icon` (Icon Composer package: `icon.json` + one full-bleed opaque 1024 px `Assets/artwork.png`, no rounded corners or margin). `compile_app_icon` runs `xcrun actool` at build time to produce `Assets.car` (macOS 26+, which draws the squircle itself) and `AppIcon.icns` (older macOS); Info.plist sets both `CFBundleIconName` and `CFBundleIconFile`. Never ship a hand-made icns alone: macOS 26+ shrinks legacy icons onto a gray plate. The logo (since 5.8.19) is an asp coiled into an @; `assets/logo.png` is the same artwork with rounded corners, for the README, and the website's icons come from it too.

**IMPORTANT**: On the build Mac, the keychain profile is `"notary"` (NOT "notarytool"). The Release workflow uses the API key variables above instead.

**IMPORTANT**: Update the version number in README.md download links when releasing a new version.

**IMPORTANT**: The menu bar app uses Sparkle with `https://github.com/CharlonTank/agents-sleep-preventer/releases/latest/download/appcast.xml` as the feed URL. Keep semver tags in the `vX.Y.Z` format and publish both the DMG and `appcast.xml` asset on every release.

**IMPORTANT**: Sparkle appcast signing prefers the keychain account `"CharlonTank-agents-sleep-preventer"` and falls back to the legacy `"CharlonTank-claude-sleep-preventer"` account while migrating existing developer machines.

## Dictation Engines

Two engines behind the model picker in Settings (`src/settings/mod.rs` `ModelEngine`):

- **Whisper** (whisper.cpp): shells out to the bundled `whisper-cli` with a GGML `.bin` model. Supports language selection and vocabulary prompt.
- **Parakeet v3** (transcribe-rs crate, feature `onnx`, ONNX Runtime statically linked): in-process transcription, ~10x faster than Whisper, auto language (25 European languages), no vocabulary support. Model = 4 files downloaded from HF `istupakov/parakeet-tdt-0.6b-v3-onnx` into `models/parakeet-tdt-0.6b-v3-int8/`.

Vocabulary words: Whisper also gets them as `--prompt`, but Parakeet cannot be prompted, so every transcript (final text and live preview, macOS and Windows) goes through `src/vocabulary.rs` `correct()`: a word or 2-3 adjacent words whose rough pronunciation key equals a vocabulary entry, or (keys ≥ 5, same first two sounds) differs by one vowel/similar consonant or one extra consonant, is replaced by the entry. Real words that differ more ("climat") are deliberately left. Keep it strict; check changes against the real `dictation-history.txt` for false positives.

Shortcut gesture (`HotkeyGesture` in `src/dictation/mod.rs`, macOS): hold = push-to-talk; a press shorter than `TAP_MAX` (300 ms) is a tap and its recording is discarded; two taps whose presses are within `DOUBLE_TAP_WINDOW` (500 ms) lock recording on (hands-free) until the next press, which stops and transcribes (its release is ignored).

Integration test: `cargo test --test parakeet_integration` (skips if the model isn't downloaded). Requires rustc >= 1.88.

## Sleep Prevention Logic

- `sync_sleep_state`: `should_prevent = !thermal && !sleep_until_user_returns && wants_awake(force) && !on_low_battery(threshold)` with `wants_awake = match force { awake => true, sleep => false, when-done => active_pids > 0, auto => manual_enabled && active_pids > 0 }`; the battery check comes last so it only runs when something wants the Mac awake. The force override (popover 4-segment control, `asp force awake|sleep|when-done|auto`) is stored in `settings.json` and read fresh on every sync so all asp processes react instantly. `asp reset` clears it back to auto.
- "Sleep when done" (`sleep_when_done_tick`, long-lived app process only): once no agent has been working for 30s and there was no user input for 60s, it saves the mode back to auto FIRST, then runs `pmset sleepnow`. If the save fails it does not sleep (otherwise every wake would sleep again).
- "Sleep when done" time limit (`sleep_prevention.sleep_by`, unix secs; `asp force when-done --within 1h30`; popover pull-down never / 30 min … 12 h plus "Custom…" (any duration typed by the user, parsed by `parse_duration_minutes`: 17h, 20 heures, 1h30, 45m), counted from the click so it also extends): past it the tick sleeps even with agents working (agents polling every few minutes would otherwise keep the Mac up all night), still only after 60s without input. It then sets `sleep_until_user_returns`, which makes `sync_sleep_state` stop preventing sleep (so a background wake can't be held awake by those agents) until input is seen again (`seconds_since_last_user_input() < 60`; the idle counter may not run during sleep, so never compare it with wall-clock time). Any `asp force`/`asp reset` clears both. The settings window only edits `enabled`: it keeps every other `sleep_prevention` field from disk on save.
- Nightly sleep (`sleep_prevention.bedtime`, local "HH:MM"; `asp bedtime 2:00|off`; "…" menu → Nightly Sleep): `bedtime_tick` (app process) takes the latest local occurrence (`last_daily_occurrence`, libc mktime) and `bedtime_action` decides: done if `bedtime_done_at` ≥ it (the CLI sets `bedtime_done_at = now` so a 2:00 bedtime set in the afternoon waits for the next night); `AlreadySlept` if `kern.waketime`/`kern.boottime` is after it (a Mac opened in the morning is not slept at the first coffee break); else sleeps once `nobody_at_the_mac()` (no input for 60 s and no `PreventUserIdleDisplaySleep` assertion, i.e. no video/presentation). Sleeping sets `sleep_until_user_returns` (overrides even force awake), turns a pending when-done back to auto, saves first, then `pmset sleepnow`.
- Low battery (`sleep_prevention.low_battery_sleep`, default `Some(10)`, serialized as `null` when off so the default doesn't come back; `asp low-battery 10|off`): on battery at or below it nothing prevents sleep, and `low_battery_tick` runs `pmset sleepnow` (at most every 2 min) when the mode wanted the Mac awake and nobody is at the Mac — `sleepnow` also beats Claude Code's own `caffeinate -i`. The menu pill shows LOW BATTERY.
- Menu bar icon (`settings.hide_menu_icon`, off by default; `asp menu-icon on|off`; "…" menu → Show in Menu Bar): the Swift app reads `menu_icon` in `asp list` every 2 s and sets `statusItem.isVisible`; an unreadable list leaves the icon as it is. Hidden, opening the app again (`applicationShouldHandleReopen`) shows the icon and its popover until that one closes: the only way in without the command, so keep it working. Another app may show ASP's state and drive it with `asp list` and `asp force`.
- Updates from the command line (`src/update.rs`): `asp update --check` prints `{"available": "X.Y.Z" or null, "installed": "X.Y.Z"}` from the feed (any failure: exit 1, reason on stderr), and `asp update` installs, then returns once the new version runs. Only the app installs: the command leaves `update-request` in the data folder, `takeUpdateRequest` (Swift, every 2 s) picks it up, and a failure comes back in `update-failure`. `UpdateDriver` wraps Sparkle's standard user driver: windows as usual, except for such a request, where it answers "install" to everything, including an update already found and waiting behind the popover's badge. ASP never installs by itself: someone asks each time.
- Re-enabling sleep only force-sleeps (`pmset sleepnow`) when the lid is closed AND no external display is active AND no input for 60s (`is_lid_closed_and_unattended`). A docked clamshell MacBook reports a closed lid and must never be slept mid-use (issue #6).
- The "Pop" at lid close (`on_lid_closed`) means "asp keeps this Mac awake", so it plays only when `SleepDisabled` is really set, not merely when an agent is working: low battery, force sleep and thermal warnings let the Mac sleep with agents working (it popped at 7 % battery and the Mac slept, 02/12/2026).
- Hook ↔ app state (working-PID markers, attention markers, notification spool) lives in the per-user temp dir (`src/runtime_dir.rs`, `confstr(_CS_DARWIN_USER_TEMP_DIR)`/AgentsSleepPreventer, mode 0700), never in the shared /tmp: other local users could forge markers there.
- Never log dictated text (the log is kept); log lengths only.
- The log (`src/logging.rs`): every hook is its own process appending to the same `asp.log`, so an entry goes out as one line in one `write_all` (`writeln!` wrote in pieces that interleaved: `[[17912354841791235484] ] …`); a message's own line breaks become ` ⏎ `. Past 10 MB the file becomes `asp.log.1` (one previous log kept); only a process whose open handle is still the file at that path renames it.
- The installed sudoers rule (`/etc/sudoers.d/agents-pmset`) only allows `pmset -a disablesleep 0|1`, `pmset -a sleep 5` and `pmset sleepnow`. Any new sudo pmset invocation must be added there too.
- Hooks run on every tool call and Claude Code waits for them, so they never spawn `ps`, `pmset` or `lsof` (on a loaded Mac with ~1000 processes `ps -eo args` took 0.5–1 s; hooks went from 0.4–1.1 s to ~20–60 ms, measured in Claude Code's `--debug` hook timings). Process info comes from libproc: `ProcessReader` (`proc_pidinfo` PROC_PIDTBSDINFO for ppid/uid, `KERN_PROCARGS2` for argv, flattened to one line like `ps`), `find_agent_ancestor` walks only the hook's ancestors, `load_process_subtree(root)` reads one agent's tree (Stop hook, stale-marker sweep), `load_process_table` everything (`asp list`). CPU % = sum of the threads' `pth_cpu_usage` (what `ps %cpu` shows), cwd = PROC_PIDVNODEPATHINFO. Thermal (`IOPMGetThermalWarningLevel`, `IOPMCopyCPUPowerStatus` "CPU_Scheduler_Limit" < 100), battery (IOPowerSources, InternalBattery) and the display assertion (`IOPMCopyAssertionsStatus`) come from IOKit.
- `ProcessInfo.arg0` is argv[0] whole and `process_tokens` keeps it as one token. Claude Desktop runs its own Claude Code from `~/Library/Application Support/Claude/claude-code/<version>/<hash>/claude.app/Contents/MacOS/claude`: with `ps` (comm cut at 16 characters, args split on spaces) those sessions were invisible and their hooks marked a dead shell. Never classify by the executable file (`proc_pidpath`): Claude Code's binary also runs its bundled `ugrep` (argv[0] `ugrep`) inside Bash tool commands, which would show up as extra sessions.
- Claude Code agent-team teammates (and post-update sessions) run the native binary directly as `…/claude/versions/<version>`: `classify_agent_process` must accept that path, not only an executable named `claude` (`is_claude_versioned_binary`).
- A descendant shell sourcing `…/shell-snapshots/snapshot-*` is a running Bash tool command; after Stop it means a background task, so `process_tree_is_busy` counts it even at 0% CPU (network-bound benchmarks, polling `sleep`).
- Stop hooks fire at end-of-turn even while background work (Claude Workflow/ultracode, Codex /ultra subagents — both in-process) continues. `cmd_stop` therefore keeps the PID marker while the agent's process tree is busy (self ≥ 0.5% CPU or any descendant ≥ 5%); `cleanup_stale_pids` removes it once the tree is quiet for 30s.
- Codex ≥ 0.160 runs the CLI sessions' turns and hooks in a shared `codex app-server --managed-daemon` (`~/.codex/packages/app-server-daemon/…`, child of launchd), so the session's terminal process is not an ancestor of the hook. When `find_agent_ancestor` meets a Codex service it reads the hook JSON (`session_id`, `cwd`) and `codex_hook_session_pid` picks the busiest Codex process in that cwd not already claimed by another live session, remembering the choice in `runtime_dir::codex_sessions_dir()/<session_id>`. No match (desktop-app thread) → the service pid holds the marker (keeps the Mac awake, no menu row). Codex services (`app-server`, also `codex -c … app-server`, and `exec-server`) are never agents: `codex_subcommand` skips options and their values.
- Claude Code keep-awake hook events: UserPromptSubmit, PreToolUse, PostToolUse, PreCompact, SubagentStart, SubagentStop (the subagent events refresh the marker during multi-agent orchestration).
- Claude Code profiles: sessions started with another `CLAUDE_CONFIG_DIR` (`~/.claude-evo`, `~/.claude-cc`…) read that profile's settings.json. `install_claude_profile_hooks` merges ASP's hooks (pointing at the single copy of the scripts in `~/.claude/hooks`) into every `~/.claude-*` dir that has a `projects/` dir, on install and from the agent loop at startup + every 60s. Running sessions pick the hooks up live. Uninstall strips them from every profile.
- `asp install` MERGES into `~/.claude/settings.json` hooks (prunes ASP-owned groups by marker, preserves user hooks). Uninstall/`xtask clean` strip only ASP-owned entries and only ASP's three scripts in `~/.claude/hooks/` — never `rm -rf` the hooks dir (users keep their own scripts there).

## Auto-Resume (`src/auto_resume.rs`)

When a network drop or an API error ends an agent's turn, ASP types a "continue" prompt into its terminal once the API answers again (`settings.auto_resume.enabled`, default on; `asp auto-resume on|off`; "…" menu toggle).

- Detection. Claude Code: the `StopFailure` hook (`~/.claude/hooks/agent-interrupted.sh` → `asp interrupted`, hook JSON on stdin) gives `error` + `last_assistant_message`; a network drop is `server_error` with "API Error: Connection refused … (ECONNREFUSED)" (verified with a dead `HTTPS_PROXY`). Since Claude Code 2.1.235 a failed turn fires StopFailure *instead of* Stop and its output is ignored, so no hook can make Claude continue by itself. `cmd_interrupted` removes the working marker like Stop. Codex: a failed turn ends its rollout with `task_complete` carrying `error.message` ("stream disconnected before completion…"); the resume thread reads the tail of the session logs whose path the daemon-run hooks stored as the second line of `codex_sessions/<id>`. When Codex simply can't connect it waits by itself ("Reconnecting... waiting for network").
- Not resumable: usage/rate limits (Claude resumes after a reset itself), auth, billing, invalid requests. `classify_message` / `classify_claude_failure`. A StopFailure of type `unknown` resumes only when its text matches `NETWORK_PATTERNS` or `SERVER_PATTERNS`; "Stream idle timeout - no chunks received" and "408 Request timeout" come that way (matched by "timeout").
- Records: `runtime_dir::interruptions_dir()/<pid>` JSON (Waiting → Resumed → removed, or Done after 3 tries in a 30-min streak). UserPromptSubmit (`turn_started`) removes it unless it is our own prompt (120 s grace); Claude's Stop removes it; a Codex `task_complete` without error after the resume removes it.
- Waiting records keep the Mac awake (`count_active_pids`) for 30 min, then the resume can still happen after wake. The menu shows `resume_note` in blue under the project.
- Resume thread (`auto_resume::spawn`, every 5 s, off the agent's main loop because curl/osascript block): the API host (api.anthropic.com / chatgpt.com) must answer any HTTP code via curl for 20 s in a row; server errors also back off 30 s / 2 min / 5 min. Delivery by the agent's tty: tmux `send-keys`, else iTerm2 `write text` (text, then a separate newline) or Terminal `do script`, only when that app is already running; "busy" (skip the tick) when it is the frontmost session and the user typed in the last 15 s. Other terminals get a one-time "type continue" notification.
- Tested end to end with a `claude-cleemo` session behind a local CONNECT proxy that was killed and restarted, and a fake `codex` binary plus a fake rollout. Test sessions use `CLAUDE_CONFIG_DIR=$HOME/.claude`.
- Hook rollout: `claude_settings_have_asp_hooks` requires the StopFailure hook, so the agent loop's 60 s profile sync re-merges older ASP hooks (also in `~/.claude` when it already has ASP hooks) and writes the script, with no setup prompt.

## Agent Notifications

Hooks spool JSON to `runtime_dir::notifications_dir()`; the running app (menubar or agent loop) drains it every ~1-2s and posts via `NSUserNotificationCenter` (`src/notifications.rs`). Files older than 10 min are dropped: hooks keep spooling while the app is closed.

- Task finished: `cmd_stop` notifies if the PID file is older than `TASK_DONE_MIN_SECS` (45s) — shorter tasks mean the user is still watching.
- Needs attention: Claude Code `Notification` hook → `~/.claude/hooks/agent-attention.sh` → `asp attention` (reads hook JSON on stdin, extracts `.message`). The attention marker file stores that message; `asp list` returns it as `attention_reason` and the menu shows it under the project.
- "Needs you" reconciliation reads Claude Code's own `<profile>/sessions/<pid>.json` status in every profile dir (`claude_config_dirs`), not only `~/.claude`: a session on `~/.claude-evo` otherwise stayed "Needs you" for up to 6h.
- `asp list` also returns each agent's running Bash tasks (`tasks`: outermost `shell-snapshots` wrapper + the command from its `eval '…'`). The menu lists them with a Stop button → `asp stop-tasks <agent pid>…`, which SIGTERMs each task's whole process tree (only Bash tasks of live agents, never the caller's own chain).
- Session names, profiles and accounts. `asp list` gives each Claude Code session:
  - its `name`, from Claude Code's `<profile>/sessions/<pid>.json` (`/rename`, else the one Claude Code made up);
  - its `profile`, from `CLAUDE_CONFIG_DIR` in the process's environment (read from `KERN_PROCARGS2`, after argv; macOS hides it for Apple's own binaries, not for Claude Code). Several profiles may share one `sessions/` dir, so the file's location doesn't tell.

  `profiles` lists each profile with its account: `oauthAccount.emailAddress` of `<profile>/.claude.json`, and for `~/.claude` the fresher of that and `~/.claude.json`.

  The menu gives a named session its own row ("project · name"), adds the profile to the row when there are several, puts the account in the header, and adds a "Claude accounts" block when profiles use different accounts. `asp sessions` prints the same view, grouped by project.

  Accounts used by no profile, quotas and switching accounts stay out of ASP (no quota tracking).
- `claude --chrome-native-host` is Chrome's extension bridge, not a session: `classify_agent_process` ignores it. The login shell that writes Claude Code's shell snapshot (`SNAPSHOT_FILE=…`) before a session's first Bash call is not a task.
- Toggle in Settings tab 1 (`notifications.enabled`, default true).

## macOS Permissions Notes

The app requests only TWO permissions: Microphone and Accessibility.

- **Install location**: the Swift app (`relocateToApplicationsIfNeeded`) asks to move itself to /Applications at the very start of `applicationDidFinishLaunching`, before the agent or any permission UI: translocated copies (DMG, ~/Downloads) show the Accessibility switch on while `AXIsProcessTrusted()` stays false. It quits other running instances, copies with `ditto --noqtn` via a staging bundle, relaunches, and terminates itself. The Rust agent no longer asks (it only exited the agent and left the translocated app running).
- **Single permissions UI**: the Swift "ASP Permissions" panel (shown at launch when something is missing, and from the menu). The Rust first-launch onboarding (`run_onboarding_if_needed`) only offers the dictation model download; don't reintroduce a second permissions window.
- **Stale grant**: the permissions panel offers "Switch already on but still red? Reset it…" → `tccutil reset Accessibility <bundle id>` + re-prompt, for a grant recorded against another copy/signature.
- **Microphone**: App must call `AVCaptureDevice.requestAccessForMediaType:` to appear in System Preferences list. The system dialog triggers automatically.
- **Accessibility**: Check with `AXIsProcessTrusted()`. Request (Swift panel) with `AXIsProcessTrustedWithOptions` + `kAXTrustedCheckOptionPrompt` — this shows the system dialog AND auto-adds the app to the Accessibility list (user just flips the switch, no manual "+"). The prompt shows only once per app; later calls are no-ops, so also open `x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility` as fallback.
- **Input Monitoring is NOT requested**: in TCC, Accessibility is a superset that covers listen-only CGEventTaps (same model as espanso/Hammerspoon). Since text injection via CGEventPost needs Accessibility anyway, Input Monitoring would be redundant. Do not re-add it.

## Telegram, Monitor, Workshop (macOS)

`config.toml` in Application Support (or `ASP_CONFIG`) holds `[telegram]`, `[monitor]` and `[workshop]`; every key has a default.

- **`asp telegram`** (`src/telegram/`) is a port of the Python sync-telegram bot.
  - Disk protocol: identical file for file (bot.json, sessions/, inbox/, pending/, groups.json, journal.jsonl, offset) with the same flock locks (`poll`, `session.<name>`, `registre`, `fils`). A Python and a Rust listener can share a folder and hand the `getUpdates` reading to each other. Keep the on-disk names (the French `how` labels) for that reason; the owner's messages are `from: "owner"`, and sync-telegram's `"charles"` reads the same (`from_owner`).
  - Another app on the machine can use the same folder. A sent document's journal entry carries its absolute path in `"file"`. The owner's message goes in `inbox/<session>/<name>.json`, written to a temporary name then renamed (a listener reads every second and deletes what it read), with `"from": "owner"`, `"routed_at"`, and `message_id` / `update_id` present but null (sync-telegram reads `entry['message_id']`). The file name must not be a plain number (those are Telegram update ids); such files come out sorted by name, before Telegram's. Anyone else than the owner gets another `"from"` and a `"speaker"`: `Bot::speaker` names the owner only for `from_owner` entries, and shows the `from` itself when there is no speaker.
  - The owner's own app can take their private messages instead of Telegram: `[telegram] private_app = "http://127.0.0.1:…/…"` in config.toml (off without it). Before a private `send` or `send --document`, `api::app_takes` asks `GET private_app/SESSION`, 1 s at most. Exactly "oui": no Telegram call, no topic, only the journal line, with a unique negative `message_id` (minus the time in µs). Anything else: Telegram as usual. `private_app_only` names a file of sessions, one per line (`*`: all): when the app doesn't answer at all (stopped, restarting), those still go to the journal only, never to Telegram; a clear answer from the app always decides. `--urgent` goes the same way, to the app without `silent`, so it rings there. The ⏳ notice (`warn_stale`: a session hasn't taken a message after 3 min) follows the same rule, as a `from: "bot"` line (`Notice::app`). It is only for the owner's own messages and a group's, never for what another session, a guest or asp wrote, and is said once as long as the message waits. `listen` and the bot's other notices always use Telegram.
  - A project group can live in that app too: `[telegram] group_app = "http://127.0.0.1:…/…"` (off without it) is asked `GET group_app/GROUP_ID` before each message into a group. "oui", or the group's id in the `private_app_only` file whatever the app says (stopped included), and nothing of that group goes to Telegram: texts, files and `--announce-group` are journal lines with the group's fields (`app_place`, `to_app`), never `silent`, and the "session away" notice isn't written at all. `--topic` with an unknown name is refused before anything is sent, since only Telegram creates topics. `group_call`, the only way from a group to Telegram, refuses such a group, so no 👀, button edit or new topic slips through. `*` in the file is for private messages only: without an answer, a group not listed by id stays on Telegram, where a member without the app still reads.
  - Settings: `[telegram] data_dir` / `keychain_service` point at an existing sync-telegram folder and its Keychain item. bot.json `name` and `language` (fr|en) set the owner's name and the messages' language.
  - Tests: `src/telegram/tests.rs` runs the routing, topics, groups and listener scenarios against a `Fake` Telegram.
  - Voice notes: Core Audio's `ExtAudioFile` decodes Ogg Opus natively. `dictation::transcribe_recording` cuts at pauses about every 15 s and loads the model once (6 min 20 transcribed in 17 s).
  - The listener transcribes in a child process, the hidden `asp telegram hear FILE [--model DIR]` (exit 0 text, 3 silent with the peak dB, 4 no model, 2 failure). Parakeet peaks at about 1.5 GB, and a process that loaded it keeps that memory after dropping the model: the listener reading Telegram for every session stayed at 1.24 GB for days. Never transcribe in the listener's own process. On Linux the child is `/proc/self/exe`, which survives an update replacing the file.
  - Text typed by anyone but the owner (by Telegram id, not by name) or forwarded reaches the session through `text::marked`: `│` before each line, so none can imitate the owner's message or an attachment. Names others choose go through `text::plain` (no line end, no bracket). Anything new that shows such text to a session must do the same.
  - `asp telegram skill` writes the generic `src/telegram/SKILL.md` into every Claude profile and never overwrites a user's own telegram skill.
  - A listener carries on in a new asp by itself (`Build`, `carry_on` in mod.rs): `asp telegram listen` notes its binary's device, inode and mtime; once another executable has stood at that path for 30 s (`Build::SETTLE`), `listen_renewing` ends with nothing received and the listener `exec`s the same listen (`--max` = what was left) in the new binary. Same pid and output file, so the session waiting on it sees nothing. Messages already in the inbox go out first. Each listener writes `"listener": {"pid", "built"}` in its session; `doctor` reads it (`listener_build`) and only reports listeners whose build is older than the installed one (start time for listeners that wrote none). The Codex hook's `listen` doesn't renew. Checked for real on 22/11/2026 with a copied binary in a scratch data folder.
  - A listener whose output file was deleted ends with nothing (exit 3) and leaves its messages in the inbox (`deleted` in mod.rs, `Renewal::unheard`). macOS's tmp_cleaner deletes at midnight what stayed untouched in /tmp for about four days, and Claude Code writes the output of background tasks there: on 29/12/2026 a five-day-old listener took a message, printed it into a deleted file and exited 0.
  - Codex (`src/telegram/codex.rs`): Codex isn't woken when a background command ends, so it can't keep `listen` beside it. Its Stop hook listens instead. `asp telegram start` run by Codex (env `CODEX_THREAD_ID`) writes `codex/<thread>.json` {session} in the data folder (one thread per name; `stop` removes it) and adds the hook group to `~/.codex/hooks.json` (`asp telegram codex`, timeout 3900 s). At each end of turn the hook reads Codex's JSON on stdin; for a bound `session_id` it runs `listen` for up to `WAIT` (1 h) and prints `{"decision": "block", "reason": …}`: the messages, an hourly quiet prompt, the end of the night, or a busy name (said once, then the turn ends: `stop_hook_active`). Nothing on stdout for any other Codex session. Codex runs the hook only once the user trusts it in `/hooks` (config.toml `[hooks.state."<hooks.json>:stop:<index>:0"]`, so keep its command text and position stable; `install_codex_hooks` puts it back right after ASP's Stop hook). `asp telegram skill` also writes `~/.codex/skills/telegram/SKILL.md`, made by `codex::skill` from SKILL.md with the listening sections rewritten. Checked for real with `codex exec --dangerously-bypass-hook-trust -c 'hooks.Stop=[…]'` on 18/11/2026: the hook woke Codex with an inbox message, it answered and stopped.
  - Relay (bot.json `relais` {url, machine, prefixe, principale}): one bot for several machines. Telegram delivers by webhook to the relay, and while a webhook is set it refuses `getUpdates` (409). With a relay, `poll_once` reads `POST /releve {ack: offset - 1}` instead (`api::Relay`). `relay_sync` sends `POST /fils` with the machine's topics and groups after each topic or group change, and every 10 min from `asp telegram relay`, the machine-wide reader. A non-empty `prefixe` shows sessions as `pc-name` and routes `pc-name: …`. The token is in the Keychain (`relay_keychain_service`) or `<data_dir>/relay-token` (0600).
  - Never call `deleteWebhook` on a bot with a webhook: it cuts the relay and the other machines. `setup` stops on a bot that has one.
  - Named topics and buttons (`send --topic` / `--buttons`, aliases `--sujet` / `--boutons`), ported from sync-telegram with the same fields: a project group's topic names live in groups.json `"topics": {"<id>": "Name"}`, learned from `forum_topic_created` / `forum_topic_edited` and from the creation message every topic message replies to (`keep`: a rename wins). Group entries carry `"topic"`. Buttons are `callback_data` `b:<rank>`; a press (a registered member, or the owner in private) is delivered with `"how": "choix"`, `"button"`, and the keyboard becomes one frozen `b:x` key. Whoever holds the `poll` lock files every update, so asp and sync-telegram must handle these alike.
  - Since 09/11/2026 Telegram refuses `createForumTopic` in the bot's private chat (`BOT_TOPIC_WRONG_HOME`, tdlib/telegram-bot-api#944); topics already created still work. `thread_of` then calls `recycle_thread`: the session takes the topic of a session stopped or gone for over a week (`SHOWN`), not bound to a group, not listening, nothing in its inbox, longest-gone first, and renames it (same rule as sync-telegram's `recycle_thread`).
  - Attachments: a download that fails for lack of an answer (network, 5xx, 429) is tried 3 times (`DOWNLOAD_PAUSES`). If it still fails, the entry keeps the message's attachment objects as `media`, and the line ends with `asp telegram fetch [--chat C] --message N`. `Bot::refetch` downloads from `media`, or, for an entry without it (filed by sync-telegram, which keeps no file_id), forwards the message to the owner with `disable_notification`, deletes the copy at once and uses the file_id Telegram returns.
  - Network: both HTTP agents (Bot API and relay) come from `api::agent()`, whose resolver `Ipv4First` puts reachable IPv4 addresses first (IPv6 calls to api.telegram.org hang now and then from some networks; IPv6 stays the fallback, and goes first without an IPv4 route). Connecting is capped at 10 s, getFile at 20 s (`FILE_TIMEOUT`), and a download whose answer hasn't started after 20 s fails (`FILE_FIRST_BYTE`), so a hung call doesn't hold the listener for 70 or 300 s.
  - The owner's night (bot.json `night`, `["23:00", "08:00"]` when missing, on the machine's clock; `[]`: no night), ported from sync-telegram on 13/11/2026. A private message to the owner (`post` without a group, a private `send_document`, the bot's notices, the monitor's alerts) goes with `disable_notification` and `"silent": true` in its journal entry, unless `--urgent` (`Extras::urgent`) or the owner wrote to that session in the last 30 min (`AWAKE`). Project groups ring as by day. `send` then prints `night_note`; `asp telegram morning` (alias `matin`) exits when the night ends. The test harness writes `"night": []` so tests don't depend on the hour.
- **`asp monitor`** (`src/monitor.rs`) is a port of claude-atelier's moniteur.
  - Memory is `phys_footprint` (`proc_pid_rusage`), never RSS, which misses compressed memory.
  - A session's `procStart` is compared with `pbi_start_tvsec` formatted in UTC, English and ps lstart style.
  - The agent runs it in its own thread (`monitor::spawn`). `deliver` posts a notification and drops the alert in the culprit session's inbox (`Bot::drop_in_inbox`, speaker "ASP"). The session is found through the `telegram listen --session` process in its tree. The owner is told when nobody can be, or when it is critical.
  - Alert JSON keys (`gravite`, `valeur`, `processus`…) are the Python tool's.
  - Anti-repeat (`filter`): an alert for the same (session, type) comes again after 20 min (`RENEWAL`), or 2 h for swap, pressure and low disk (`MACHINE_RENEWAL`), sooner if graver or the value ×1.5. Swap stays above 8 GB and the disk under 30 GB free for days on this Mac: with 20 min the heaviest session got 95 alerts a day (each one a turn of it), and the owner 375 messages a day in the « moniteur » thread (alerts for sessions without a listener, and the disk) (22/11/2026).
- **`asp workshop`** (`src/workshop.rs`) is a port of claude-atelier's atelier.
  - Sessions are resumed by id (a duplicate name opens a picker), using `custom-title.json` or the last custom-title line.
  - `[workshop] may_open` (empty by default) is a command asked before each session opens, with the session name as its last argument: exit 0 opens it; another code, a missing command, a signal or no answer in 10 s leaves it closed, `--force` or not. It is asked once at the start (`--only` on a refused session exits 5 and opens nothing), then again just before Claude starts, in the pane's own shell line (`shell_line`). Another tool decides which sessions the user closed or moved to another machine: ASP never reads its files.
  - The detached `workshop-pilot` walks down to "Yes, I trust this folder" before Enter. It types each text without a newline, then Enter on its own: iTerm `write text … without newline` then character 13, or tmux `send-keys -l -- text` then `send-keys Enter`.
  - `[workshop] terminal` picks the terminal. The default is tmux inside tmux, over SSH or without iTerm (servers), iTerm otherwise. Outside tmux, a detached `tmux_session` ("asp") is created; attach it with `tmux attach -t asp`. Both backends were tested end to end with two scratch sessions.
- **Linux (server mode)**: `src/linux.rs` is the crate root on Linux (`include!` like macos.rs).
  - Commands: telegram, monitor, workshop (tmux), `serve` (the watch, in the foreground) and `service install|uninstall` (systemd user unit `asp.service`, with linger).
  - Shared pieces: processes from /proc behind the same `ProcessInfo` / `load_process_table` / `get_process_cwd` names; `monitor::system` per platform (Pss+SwapPss, PSI pressure, /proc/meminfo); `voice.rs` (chunked Parakeet, also used by dictation); `claude_profiles.rs`.
  - Linux specifics: the bot token is `<data_dir>/token` (0600), voice notes are decoded by ffmpeg, `asp telegram voice` downloads the model, and there are no notifications.
  - CI: the Linux workflow builds on ubuntu-24.04, never ubuntu-latest, and fails if the binary needs more than glibc 2.39 (releases up to 5.8.20 needed 2.43 and didn't start on most servers). It tests the build and uploads `AgentsSleepPreventer-X-linux-x86_64.tar.gz`. Releases require it in `dist/`, like the Windows zip. The website serves `install.sh`.
  - CI on every push: the macOS, Linux and Windows workflows each run `cargo clippy --all-targets -- -D warnings` and the tests, so keep clippy at 0 warnings on all three. Code used by one platform only gets `#[cfg(...)]`, not `allow(dead_code)`.
- **The `asp` CLI on the PATH** (`/usr/local/bin/asp`) is a symlink to the app's binary (`sync_installed_cli`; the agent fixes old copies at startup).
- **A fresh target dir** (worktree) fails to build `coreaudio-sys` with the MacOSX27 SDK ("KernelKit requires -fdefine_target_os_macros"). Build with `COREAUDIO_SDK_PATH=/Library/Developer/CommandLineTools/SDKs/MacOSX26.sdk`.

## AppleScript Gotchas

- `--` in AppleScript starts a comment. Use short flags like `-y` instead of `--yes` when running commands via AppleScript.
- Use `osascript -e "..."` via `Command::new()` instead of `NSAppleScript` - it's more reliable.
- `asp agent` lives in the app bundle, so LaunchServices registers it as a second "Agent Session Pilot" (`lsappinfo list` shows two UIElement apps with the bundle id): `quit app "AgentsSleepPreventer"`, launchers' Quit and `NSRunningApplication.terminate()` by bundle id reach it. It pumps events itself (`pump_run_loop_once`, no `[NSApp run]`, so AppKit never installs its quit handler) and refused the quit (-1708). `forward_quit_to_menu_bar_app` installs a quit Apple Event handler that asks the parent menu bar app to terminate (its `applicationWillTerminate` stops the agent), or exits when the agent runs on its own.
