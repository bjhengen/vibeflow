# vibeflow

> A GPU-accelerated Linux terminal emulator that knows when your AI tool is waiting on you.

## Install

```sh
cargo install vibeflow
```

Or download a single-file AppImage from the [GitHub Releases](https://github.com/bjhengen/vibeflow/releases).

## Quick start

Launch it: `vibeflow`. Open a new tab with `Ctrl+Shift+T`. The per-tab indicator stripe shows the AI-state for that tab:

- **Blue** — AI tool is working
- **Green** — AI tool has finished
- **Amber (pulsing)** — AI tool is waiting on you
- **Red** — AI tool has failed
- **Gray** — idle
- **Neutral** — plain shell / no AI state

Claude Code 2.1.295 or later and Pi 1.5.0 or later need no setup. A program reports its state through OSC 7501 (the [Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status), a draft maintained outside this project) or vibeflow's own **OSC 1338** (see the [`vibeflow-protocol`](https://crates.io/crates/vibeflow-protocol) crate); for AI tools that report nothing, vibeflow makes an educated guess.

### Make AI-state work with Claude Code

What you need depends on your version (`claude --version`):

- **2.1.295 or later:** nothing.
- **2.1.139 to 2.1.294:** update Claude Code. Until you do, the tab shows vibeflow's guess, and hooks cannot help.
- **Before 2.1.139:** [add the hooks](https://github.com/bjhengen/vibeflow#make-ai-state-work-with-claude-code) (they need `cargo install vibeflow-protocol`).

## License

Dual-licensed under either of MIT or Apache-2.0 at your option. See the [GitHub repository](https://github.com/bjhengen/vibeflow) for the full README, configuration reference, themes, and protocol documentation.
