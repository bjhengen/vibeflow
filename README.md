<p align="center">
  <img src="assets/vibeflow_logo_lockup.png" alt="vibeflow" width="520">
</p>

<p align="center"><em>A GPU-accelerated Linux terminal that knows when your AI tool is waiting on you.</em></p>

<p align="center">
  <a href="https://github.com/bjhengen/vibeflow/actions/workflows/ci.yml"><img src="https://github.com/bjhengen/vibeflow/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://crates.io/crates/vibeflow"><img src="https://img.shields.io/crates/v/vibeflow.svg?label=crates.io%3Avibeflow" alt="crates.io: vibeflow"></a>
  <a href="https://www.npmjs.com/package/vibeflow-protocol"><img src="https://img.shields.io/npm/v/vibeflow-protocol.svg?label=npm%3Avibeflow-protocol" alt="npm: vibeflow-protocol"></a>
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="license: MIT OR Apache-2.0"></a>
</p>

<p align="center">
  <img src="assets/vibeflow_screenshot_states.png" alt="vibeflow tab bar: Codex working (blue stripe), Claude and OpenCode waiting on you (amber stripe)" width="800">
</p>
<p align="center"><sub>Three AI tools, three tabs — Codex is <strong>working</strong> (blue), Claude and OpenCode are <strong>waiting on you</strong> (amber).</sub></p>

## The idea

A modern terminal renders glyphs faster, but it doesn't know what's happening inside it. vibeflow does: every tab carries a small indicator stripe showing whether the program inside is **working**, **finished**, **waiting on you**, **failed** or **idle**. That awareness becomes especially valuable with AI assistants — you can glance at the tab bar and tell at a distance which conversations need you back, without alt-tabbing through them.

Current Claude Code and Pi tell vibeflow their state themselves, with nothing to set up. Other programs can do the same through either of two protocols: the [Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status) (OSC 7501), or vibeflow's own **OSC 1338**, published in this repo as a [Rust crate](https://crates.io/crates/vibeflow-protocol) and a [TypeScript binding](https://www.npmjs.com/package/vibeflow-protocol). For AI tools that report nothing, vibeflow makes an educated guess.

## How vibeflow learns the state

| Stripe | What it means |
|---|---|
| Blue | Working |
| Green | Finished |
| Amber, pulsing | Waiting on you |
| Red | Failed |
| Gray | Idle |

Only amber pulses, and you can [turn that off](#configuration). When a program reports through OSC 7501, green and red stay until you type or paste in that tab, or the program reports something new. Scrolling, clicking, shortcuts and switching tabs do not clear them.

Three tiers, in priority order:

1. **Tier 1 — The program says so.** The program prints a short escape sequence, which the terminal reads and does not display, whenever its state changes. vibeflow understands the [Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status) (OSC 7501, draft revision 0.4) first, and OSC 1338 second. While a program reports through OSC 7501, OSC 1338 frames in that tab are ignored and the heuristic does not guess about it.
2. **Tier 2 — Wrapper shims.** Drop-in launchers (e.g. `vibeflow-claude`) that watch the tool's output and emit OSC 1338 on its behalf — for tools that don't natively support it. *(Planned, post-v0.1.)*
3. **Tier 3 — `/proc` heuristic.** As a fallback for tools in the configured AI list (`[ai] tools`), vibeflow infers state from foreground-process activity and output silence: blue while output arrives, amber after it goes quiet. This is a guess, so amber can mean only that the tool is quiet, and it never shows green or red. It matches the foreground process by name and transparently resolves interpreter-wrapped CLIs — e.g. Codex, shipped as `node /usr/bin/codex`, is detected as `codex` rather than `node`. Lower-fidelity, but works for tools that report nothing.

### Works with no setup

- Claude Code 2.1.295 or later.
- Pi 1.5.0 or later.
- Any other program that speaks OSC 7501.

This needs a vibeflow newer than 0.2.2, which until the next release means [building from source](#from-source). On 0.2.2 and earlier, a current Claude Code tab shows the Tier-3 heuristic's guess.

A program that reports this way and is then killed does not leave its tab stuck: blue, amber or gray goes away by itself, also in a plain shell. Over SSH, vibeflow sees `ssh` as the running program, so a program killed on the remote machine can keep its colour until `ssh` exits, unless the remote shell sends [OSC 133 prompt markers](#plain-shell-caveat). vibeflow does not show the messages and titles that a program sends with a report.

## Features (v0.1)

- GPU rendering (wgpu) — fast, smooth scrollback.
- Multiple tabs with per-tab AI-state indicator + title.
- Drag tabs to reorder (live snap); `Ctrl+Shift+PgUp`/`PgDn` moves the active tab.
- Several windows: right-click a tab and choose **Move to New Window**, or **Move to Window: …** to send it to another vibeflow window. The session keeps running. On X11 you can also drag a tab off its bar to open it in a new window, or onto another window's bar to move it there.
- Full iTerm2 color-scheme import (`vibeflow --import-colors <path>`).
- Truecolor, italics, color emoji.
- Configurable bell (`visual` / `audible` / `both` / `silent`, debounced).
- Block (Alt+drag) and shift-extend selection; clipboard via arboard.
- xterm-style modifier arrow keys.
- Hot-reload config (`~/.config/vibeflow/config.toml`).
- AI state reported by the program (OSC 7501 or OSC 1338), with a `/proc` heuristic fallback.
- OSC 52 clipboard write (for `vim "+y`, tmux pass-through, remote SSH copy)
  — read intentionally not implemented for security reasons.

<p align="center">
  <img src="assets/vibeflow_screenshot_fullscreen.png" alt="A full vibeflow window running Claude Code, with three state-indicating tabs above GPU-rendered terminal content" width="760">
</p>
<p align="center"><sub>A full vibeflow window running Claude Code — GPU-rendered text and color, with the per-tab state indicators live above.</sub></p>

## Install

### crates.io (recommended)

```sh
cargo install vibeflow
```

The protocol crate provides the `vibeflow-emit` CLI for your own hooks and scripts. Current Claude Code and Pi do not need it; the [hooks for older Claude Code](#make-ai-state-work-with-claude-code) do:

```sh
cargo install vibeflow-protocol
```

### AppImage (single file, no toolchain)

Download `vibeflow-x86_64.AppImage` from the [latest release](https://github.com/bjhengen/vibeflow/releases/latest):

```sh
chmod +x vibeflow-x86_64.AppImage
./vibeflow-x86_64.AppImage
```

Built on `ubuntu-latest` (x86_64). On older distros, prefer `cargo install` or build from source.

### From source

```sh
git clone https://github.com/bjhengen/vibeflow.git
cd vibeflow
cargo build --release
./target/release/vibeflow
```

## Quick start

Launch `vibeflow`. If you use Claude Code 2.1.295 or later, or Pi 1.5.0 or later, there is nothing to set up: run `claude` or `pi` in a tab and the stripe follows it. (This needs a vibeflow newer than 0.2.2; for now, [build from source](#from-source).)

New tab: `Ctrl+Shift+T`. Cycle tabs: `Ctrl+Tab` / `Ctrl+Shift+Tab`.

### Make AI-state work with Claude Code

What you need depends on your version (`claude --version`):

- **2.1.295 or later:** nothing. Claude Code reports its state to vibeflow by itself.
- **2.1.139 to 2.1.294:** update Claude Code. These versions do not report their state, and they run hooks without terminal access, so hooks cannot reach vibeflow either. Until you update, the tab shows the Tier-3 guess.
- **Before 2.1.139:** add the hooks below.

Since 2.1.139, Claude Code runs hooks without terminal access. If you added these hooks earlier and have updated since, they no longer do anything.

For versions before 2.1.139, add these hooks to `~/.claude/settings.json` (the **five-hook** set — fewer than five and you'll see spurious flickering during multi-tool-call turns; this is a Claude Code semantic, not a vibeflow bug):

```json
{
  "hooks": {
    "UserPromptSubmit": [{"hooks": [{"type": "command", "command": "vibeflow-emit working --tool=claude"}]}],
    "PreToolUse":       [{"matcher": "*", "hooks": [{"type": "command", "command": "vibeflow-emit working --tool=claude"}]}],
    "PostToolUse":      [{"matcher": "*", "hooks": [{"type": "command", "command": "vibeflow-emit working --tool=claude"}]}],
    "Stop":             [{"hooks": [{"type": "command", "command": "vibeflow-emit waiting --tool=claude"}]}],
    "Notification":     [{"hooks": [{"type": "command", "command": "vibeflow-emit waiting --tool=claude"}]}]
  }
}
```

For other tools (Codex, opencode, aider, …), the Tier-3 `/proc` heuristic is the fallback (lower-fidelity) until Tier-2 wrapper shims land. A tool whose hooks can write to the terminal can call `vibeflow-emit` from them, in the same shape as above.

### Plain-shell caveat

The amber case described here concerns OSC 1338 only, for example from your own hooks or scripts. The prompt markers below also help with OSC 7501 over SSH, when added to the remote shell. vibeflow is a faithful renderer of the signals it receives. A **bare shell** (no OSC 133 prompt-marker integration, no AI tool) emits no state signal — so a tab that OSC 1338 put in the **waiting** state (amber) can legitimately persist amber until the next OSC 1338 frame or until OSC 133 prompt markers are enabled in your `PS1`. This is the intended *"needs you, still unacknowledged"* semantics, not a stuck state. Bash users wanting prompt-driven recovery in plain shells should enable OSC 133 in their prompt; a typical addition:

```sh
# In ~/.bashrc (after any other PS1 customisation)
PS1='\[\e]133;A\a\]'"$PS1"'\[\e]133;B\a\]'
PROMPT_COMMAND='printf "\e]133;D\a"'"${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
```

## Configuration

Config lives at `~/.config/vibeflow/config.toml` and hot-reloads on save. Themes are imported as iTerm2 `.itermcolors` files:

```sh
vibeflow --import-colors path/to/scheme.itermcolors [--overwrite]
```

Themes land in `~/.config/vibeflow/themes/` and can be selected via the tab context menu or the `[colors] preset` config key.

The `waiting`-state indicator pulses by default; the other colours are steady. Over VNC (or another remote/software X server) that continuous animation can cause full-screen flicker — each pulse frame re-presents the whole surface, which the remote re-encodes as a full-screen update. Render the indicator steady instead with:

```toml
[ui]
indicator_pulse = false
```

Local GPU displays are unaffected and can keep the default.

The red of a failed run can be changed with `[colors] indicator_error`. Colours in the config need eight hex digits; this is the default:

```toml
[colors]
indicator_error = "#FF4D4DFF"
```

OSC 52 clipboard *write* (used by `vim "+y`, tmux, remote-SSH copy) is honored
by default, which means terminal output can set your system clipboard. To stop
untrusted output from doing that, opt out:

```toml
[clipboard]
allow_osc52_write = false
```

OSC 52 clipboard *read* is never implemented (a clipboard-exfiltration vector),
regardless of this setting.

Keybindings (default; configurable):

| Action | Shortcut |
|---|---|
| New tab | `Ctrl+Shift+T` |
| Close tab | `Ctrl+Shift+W` |
| Next tab | `Ctrl+Tab` |
| Previous tab | `Ctrl+Shift+Tab` |
| Move tab left | `Ctrl+Shift+PgUp` |
| Move tab right | `Ctrl+Shift+PgDn` |
| Copy | `Ctrl+Shift+C` |
| Paste | `Ctrl+Shift+V` |
| About (shows the version) | `Ctrl+Shift+I` |
| Scrollback up/down | `Shift+PgUp` / `Shift+PgDn` |

To see which version you are running: `vibeflow --version`, or open About (`Ctrl+Shift+I`, or right-click the terminal and choose **About vibeflow**).

## Protocol

vibeflow reads two protocols:

- **OSC 7501**, the [Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status), a draft (revision 0.4) maintained outside this project. A program first asks whether the terminal understands it, and vibeflow answers that it does.
- **OSC 1338**, vibeflow's own. Its wire format is specified in [`docs/protocol.md`](docs/protocol.md), which also says [how the two work together](docs/protocol.md#relationship-to-osc-7501).

Reference implementations of OSC 1338:

- Rust: [`vibeflow-protocol`](https://crates.io/crates/vibeflow-protocol) (includes the `vibeflow-emit` CLI).
- TypeScript: [`vibeflow-protocol`](https://www.npmjs.com/package/vibeflow-protocol) on npm.

## Contributing / testing

See [`docs/TESTING.md`](docs/TESTING.md) for the local test matrix. CI runs `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test --workspace --all-targets`, `cargo doc`, three 60-second fuzz runs (protocol parser, OSC dispatcher and program status parser), and the npm binding build/test.

## License

Dual-licensed under either of:

- Apache License 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.

---

*vibeflow is a personal open-source project by [Brian Hengen](https://github.com/bjhengen). Views and projects are my own, not affiliated with or endorsed by any employer.*
