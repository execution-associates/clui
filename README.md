# clui

A ratatui TUI that renders Claude Code and Codex (OpenAI) usage limits the
same way fulcrum's "Usage Limits" monitoring tab does: a grid of cards, each
with a circular progress gauge, the limit name, and a human-friendly reset
time.

```
 Claude Code · Usage Limits
╭──────────────────────────────╮╭────────────────────────────────────╮
│     ⢀⣀⣤⣤⣤⣄⣀                  ││     ⢀⣀⣤⣤⣤⣄⣀                        │
│   ⣤⣾⣿⠿⠛⠛⠛⠻⢿⣿⣦⡄               ││   ⣤⣾⣿⠿⠛⠛⠛⠻⢿⣿⣦⡄                     │
│ ⣼⣿⠃          ⢻⣿⡄  5-Hour     ││ ⣼⣿⠃          ⢻⣿⡄  7-Day Rolling    │
│ ⣿⣿    10%    ⢸⣿⡇  Block      ││ ⣿⣿    10%    ⢸⣿⡇  Resets Mon 02:00 │
│ ⢹⣿⣆         ⢀⣾⣿⠁  Resets in  ││ ⢹⣿⣆         ⢀⣾⣿⠁  · 41% through    │
│   ⠉⠻⢿⣿⣶⣶⣶⣾⣿⠿⠋⁁   3h 54m     ││   ⠉⠻⢿⣿⣶⣶⣶⣾⣿⠿⠋⁁   week             │
╰──────────────────────────────╯╰────────────────────────────────────╯
 Codex · Plus
╭──────────────────────────────╮╭────────────────────────────────────╮
│ ⣼⣿⠃          ⢻⣿⡄  Session    ││ ⣼⣿⠃          ⢻⣿⡄  Weekly           │
│ ⣿⣿     1%    ⢸⣿⡇  Resets in  ││ ⣿⣿     0%    ⢸⣿⡇  Resets Jun 17    │
│ ⢹⣿⣆         ⢀⣾⣿⠁  4h 59m     ││ ⢹⣿⣆         ⢀⣾⣿⠁  22:21            │
╰──────────────────────────────╯╰────────────────────────────────────╯
 q quit  r refresh  ·  updated 22:21:30
```

## Data sources

### Claude Code

Same as fulcrum (`server/routes/monitoring.ts`):

1. Reads the OAuth token from `~/.claude/.credentials.json`
   (`claudeAiOauth.accessToken`, must start with `sk-ant-oat`), falling back
   to the GNOME keyring via `secret-tool`.
2. Calls `GET https://api.anthropic.com/api/oauth/usage` with the
   `anthropic-beta: oauth-2025-04-20` header.
3. Renders up to four limit blocks: **5-Hour Block**, **7-Day Rolling**,
   **Opus Weekly**, **Sonnet Weekly** (the model-specific cards only appear
   when the API reports them, as in fulcrum).

### Codex

Same as [CodexBar](https://github.com/steipete/CodexBar)'s OAuth fetcher:

1. Reads credentials from `$CODEX_HOME/auth.json` (default `~/.codex/auth.json`):
   a top-level `OPENAI_API_KEY` if present, otherwise `tokens.access_token`
   plus `tokens.account_id`.
2. Calls `GET https://chatgpt.com/backend-api/wham/usage` with
   `Authorization: Bearer …` and `ChatGPT-Account-Id: …` headers.
3. Refreshes tokens via `POST https://auth.openai.com/oauth/token` (CodexBar's
   client id) when `last_refresh` is older than 8 days or the API returns
   401/403, writing the new tokens back to `auth.json`.
4. Normalizes the two rate-limit windows by size — smaller is **Session**
   (5h), larger is **Weekly** — and shows the plan from `plan_type`
   (`pro` → "Pro 20x", `pro_lite` → "Pro 5x", else title-cased).

## Rendering parity with fulcrum

- Radial gauge starting at 12 o'clock sweeping clockwise (fulcrum: Recharts
  RadialBarChart, 90° → -270°), drawn with braille canvas points; dim
  background ring behind the colored sweep.
- Percentage centered in the ring, color-coded by usage: **< 70%** teal,
  **70–89%** muted gray, **≥ 90%** red.
- Subtitles use fulcrum's exact formats: `Resets in 2h 30m`,
  `Resets Tomorrow 14:30` / `Wed 14:30` / `Dec 24 14:30`, and
  `N% through week` for the 7-day card.
- Auto-refreshes every 60s. On HTTP 429 it backs off exponentially (up to
  15 min), honoring `Retry-After`; manual refresh (`r`) is rate-limited too
  and never bypasses a backoff.

## Usage

```sh
cargo run --release
```

Keys: `q`/`Esc` quit, `r` refresh now.
