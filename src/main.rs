use std::{
    io,
    path::PathBuf,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, Datelike, Local, SecondsFormat, Utc};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    symbols::Marker,
    text::{Line, Span},
    widgets::{
        canvas::{Canvas, Points},
        Block, BorderType, Borders, Paragraph, Wrap,
    },
    Frame, Terminal,
};

// Usage limits move slowly; poll gently so we never burden the APIs.
const BASE_INTERVAL: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);
const MANUAL_SPACING: Duration = Duration::from_secs(5);
// Cached results older than this aren't shown at startup (a passed reset
// would make them actively wrong, not just stale).
const CACHE_MAX_AGE: Duration = Duration::from_secs(60 * 60);
// How often a running session re-asks the terminal for its background, so the
// default theme follows live dark/light toggles (lasso, for one, repaints the
// xterm.js palette in place without any signal to the running process).
const BG_CHECK_INTERVAL: Duration = Duration::from_secs(2);
// Runtime re-checks ride the UI thread, so they get a short leash; a miss just
// means the theme updates on a later check.
const BG_CHECK_TIMEOUT: Duration = Duration::from_millis(400);
const USER_AGENT: &str = concat!("clui/", env!("CARGO_PKG_VERSION"));
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_REFRESH_URL: &str = "https://auth.openai.com/oauth/token";
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

// ---------- theme ----------

#[derive(Clone, PartialEq)]
struct Theme {
    gauge_low: Color,  // < 70% used
    gauge_mid: Color,  // 70–89%
    gauge_high: Color, // >= 90%
    ring_bg: Color,
    accent: Color,
    dim: Color,
    error: Color,
    border: Color,
}

impl Theme {
    // Gauge thresholds (Nothing data-status): <70% monochrome (in range),
    // 70-89% warning amber, >=90% accent red.
    fn gauge_color(&self, pct: f64) -> Color {
        if pct >= 90.0 {
            self.gauge_high
        } else if pct >= 70.0 {
            self.gauge_mid
        } else {
            self.gauge_low
        }
    }
}

fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

// Nothing design system: monochrome canvas, color only as data status. The
// gauge value reads as *brightness* (white on dark / black on light) while in
// range, shifting to amber then red as it fills — color encodes the value, not
// decoration. Fixed RGB throughout (named ANSI colors can't be trusted to stay
// legible across terminal palettes). Mirrors lasso's --h-* light/dark seam.
fn default_theme(light_bg: bool) -> Theme {
    if light_bg {
        // "Printed technical manual" — black ink on warm off-white paper.
        Theme {
            gauge_low: rgb(0x1a1a1a),  // in range → black ink (text-primary)
            gauge_mid: rgb(0x9a7b1f),  // 70-89% → warning amber (darkened)
            gauge_high: rgb(0xc0141b), // >=90% → Nothing red (darkened)
            ring_bg: rgb(0xcccccc),    // unfilled ring → light seam
            accent: rgb(0x1a1a1a),     // monochrome active signal (black)
            dim: rgb(0x666666),        // text-secondary
            error: rgb(0xc0141b),      // Nothing red
            border: rgb(0xc4c4c4),     // card outline (flat, no shadow)
        }
    } else {
        // "Instrument panel in a dark room" — white data glowing on OLED black.
        Theme {
            gauge_low: rgb(0xededed),  // in range → text-display white
            gauge_mid: rgb(0xd4a843),  // 70-89% → warning amber
            gauge_high: rgb(0xd71921), // >=90% → Nothing red
            ring_bg: rgb(0x2a2a2a),    // unfilled ring → subtle seam
            accent: rgb(0xf0f0f0),     // monochrome active signal (white)
            dim: rgb(0x8a8a8a),        // text-secondary
            error: rgb(0xd71921),      // Nothing red
            border: rgb(0x333333),     // card outline (flat, no shadow)
        }
    }
}

// ---------- theme mode ----------

// The user-selectable theme states cycled by `t` (and set by `--theme`).
// Auto/Light/Dark are the "system" palette — clui's own light/dark design,
// following the terminal/lasso background as it always has. Herdr instead
// matches the active herdr theme, read from herdr's config file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ThemeMode {
    Auto,
    Light,
    Dark,
    Herdr,
}

impl ThemeMode {
    // `t` cycles auto → light → dark → herdr → auto.
    fn next(self) -> ThemeMode {
        match self {
            ThemeMode::Auto => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
            ThemeMode::Dark => ThemeMode::Herdr,
            ThemeMode::Herdr => ThemeMode::Auto,
        }
    }

    fn label(self) -> &'static str {
        match self {
            ThemeMode::Auto => "auto",
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
            ThemeMode::Herdr => "herdr",
        }
    }

    // Auto and Herdr both track the terminal background — Auto for clui's
    // light/dark design, Herdr for herdr themes configured with auto_switch —
    // so background detection keeps running in both. Light/Dark are pinned.
    fn follows_background(self) -> bool {
        matches!(self, ThemeMode::Auto | ThemeMode::Herdr)
    }
}

// Resolve the palette for the current mode. `light_bg` is the last detected
// terminal background (true = light); it drives Auto and herdr's auto_switch.
fn compute_theme(mode: ThemeMode, light_bg: bool) -> Theme {
    match mode {
        ThemeMode::Auto => default_theme(light_bg),
        ThemeMode::Light => default_theme(true),
        ThemeMode::Dark => default_theme(false),
        // Fall back to the system palette when herdr has no readable config.
        ThemeMode::Herdr => read_herdr_theme(light_bg).unwrap_or_else(|| default_theme(light_bg)),
    }
}

// ---------- herdr theme ----------

// The subset of herdr's Palette tokens clui actually paints, ported verbatim
// from herdr (src/app/state.rs). Stored as ratatui colors so themes built on
// named/reset ANSI colors (herdr's "terminal" theme) carry through unchanged.
struct HerdrColors {
    accent: Color,
    surface0: Color,
    surface1: Color,
    overlay0: Color,
    text: Color,
    yellow: Color,
    red: Color,
}

// Map herdr's palette onto clui's Theme. clui keeps its own design intent —
// the gauge value reads as brightness (herdr `text`) while in range, then
// escalates to `yellow` and `red` — but every color now comes from the active
// herdr theme rather than clui's built-in light/dark scheme.
fn herdr_to_theme(c: HerdrColors) -> Theme {
    Theme {
        gauge_low: c.text,
        gauge_mid: c.yellow,
        gauge_high: c.red,
        ring_bg: c.surface0,
        accent: c.accent,
        dim: c.overlay0,
        error: c.red,
        border: c.surface1,
    }
}

// Resolve a herdr theme name to its palette, mirroring herdr's name
// normalization and aliases (Palette::from_name). Returns None for unknown
// names so the caller can fall back to catppuccin, exactly as herdr does.
fn herdr_palette_from_name(name: &str) -> Option<HerdrColors> {
    let c = |accent, surface0, surface1, overlay0, text, yellow, red| HerdrColors {
        accent,
        surface0,
        surface1,
        overlay0,
        text,
        yellow,
        red,
    };
    use Color::Rgb;
    Some(match name.to_lowercase().replace([' ', '_'], "-").as_str() {
        "catppuccin" | "catppuccin-mocha" => c(
            Rgb(137, 180, 250),
            Rgb(49, 50, 68),
            Rgb(69, 71, 90),
            Rgb(108, 112, 134),
            Rgb(205, 214, 244),
            Rgb(249, 226, 175),
            Rgb(243, 139, 168),
        ),
        "catppuccin-latte" | "latte" | "light" => c(
            Rgb(30, 102, 245),
            Rgb(204, 208, 218),
            Rgb(188, 192, 204),
            Rgb(156, 160, 176),
            Rgb(76, 79, 105),
            Rgb(223, 142, 29),
            Rgb(210, 15, 57),
        ),
        "terminal" => c(
            Color::Blue,
            Color::Reset,
            Color::DarkGray,
            Color::Gray,
            Color::Reset,
            Color::Yellow,
            Color::LightRed,
        ),
        "tokyo-night" | "tokyonight" => c(
            Rgb(122, 162, 247),
            Rgb(36, 40, 59),
            Rgb(65, 72, 104),
            Rgb(86, 95, 137),
            Rgb(192, 202, 245),
            Rgb(224, 175, 104),
            Rgb(247, 118, 142),
        ),
        "tokyo-night-day" | "tokyo-day" | "tokyonight-day" => c(
            Rgb(46, 125, 233),
            Rgb(196, 200, 218),
            Rgb(168, 174, 203),
            Rgb(137, 144, 179),
            Rgb(55, 96, 191),
            Rgb(140, 108, 62),
            Rgb(245, 42, 101),
        ),
        "dracula" => c(
            Rgb(189, 147, 249),
            Rgb(68, 71, 90),
            Rgb(98, 114, 164),
            Rgb(98, 114, 164),
            Rgb(248, 248, 242),
            Rgb(241, 250, 140),
            Rgb(255, 85, 85),
        ),
        "nord" => c(
            Rgb(136, 192, 208),
            Rgb(59, 66, 82),
            Rgb(67, 76, 94),
            Rgb(76, 86, 106),
            Rgb(236, 239, 244),
            Rgb(235, 203, 139),
            Rgb(191, 97, 106),
        ),
        "gruvbox" | "gruvbox-dark" => c(
            Rgb(215, 153, 33),
            Rgb(60, 56, 54),
            Rgb(80, 73, 69),
            Rgb(146, 131, 116),
            Rgb(235, 219, 178),
            Rgb(250, 189, 47),
            Rgb(251, 73, 52),
        ),
        "gruvbox-light" => c(
            Rgb(7, 102, 120),
            Rgb(235, 219, 178),
            Rgb(213, 196, 161),
            Rgb(146, 131, 116),
            Rgb(60, 56, 54),
            Rgb(181, 118, 20),
            Rgb(157, 0, 6),
        ),
        "one-dark" | "onedark" => c(
            Rgb(97, 175, 239),
            Rgb(44, 49, 58),
            Rgb(62, 68, 81),
            Rgb(92, 99, 112),
            Rgb(171, 178, 191),
            Rgb(229, 192, 123),
            Rgb(224, 108, 117),
        ),
        "one-light" | "onelight" => c(
            Rgb(64, 120, 242),
            Rgb(240, 240, 241),
            Rgb(229, 229, 230),
            Rgb(160, 161, 167),
            Rgb(56, 58, 66),
            Rgb(193, 132, 1),
            Rgb(228, 86, 73),
        ),
        "solarized" | "solarized-dark" => c(
            Rgb(38, 139, 210),
            Rgb(7, 54, 66),
            Rgb(88, 110, 117),
            Rgb(88, 110, 117),
            Rgb(147, 161, 161),
            Rgb(181, 137, 0),
            Rgb(220, 50, 47),
        ),
        "solarized-light" => c(
            Rgb(38, 139, 210),
            Rgb(238, 232, 213),
            Rgb(147, 161, 161),
            Rgb(147, 161, 161),
            Rgb(101, 123, 131),
            Rgb(181, 137, 0),
            Rgb(220, 50, 47),
        ),
        "kanagawa" => c(
            Rgb(126, 156, 216),
            Rgb(42, 42, 55),
            Rgb(54, 54, 70),
            Rgb(114, 113, 105),
            Rgb(220, 215, 186),
            Rgb(192, 163, 110),
            Rgb(195, 64, 67),
        ),
        "kanagawa-lotus" | "lotus" => c(
            Rgb(77, 105, 155),
            Rgb(220, 213, 172),
            Rgb(201, 203, 209),
            Rgb(160, 156, 172),
            Rgb(84, 84, 100),
            Rgb(119, 113, 63),
            Rgb(200, 64, 83),
        ),
        "rose-pine" | "rosepine" => c(
            Rgb(196, 167, 231),
            Rgb(31, 29, 46),
            Rgb(38, 35, 58),
            Rgb(110, 106, 134),
            Rgb(224, 222, 244),
            Rgb(246, 193, 119),
            Rgb(235, 111, 146),
        ),
        "rose-pine-dawn" | "rosepine-dawn" | "dawn" => c(
            Rgb(144, 122, 169),
            Rgb(242, 233, 225),
            Rgb(255, 250, 243),
            Rgb(152, 147, 165),
            Rgb(70, 66, 97),
            Rgb(234, 157, 52),
            Rgb(180, 99, 122),
        ),
        "vesper" => c(
            Rgb(255, 199, 153),
            Rgb(35, 35, 35),
            Rgb(40, 40, 40),
            Rgb(92, 92, 92),
            Rgb(255, 255, 255),
            Rgb(255, 199, 153),
            Rgb(255, 128, 128),
        ),
        _ => return None,
    })
}

// herdr's auto_switch picks a dark/light variant of the configured theme when
// dark_name/light_name aren't set explicitly. Mirrors herdr's
// sibling_theme_names: returns (dark, light).
fn herdr_sibling_names(name: &str) -> (String, String) {
    let (dark, light) = match name.to_lowercase().replace([' ', '_'], "-").as_str() {
        "catppuccin" | "catppuccin-mocha" | "catppuccin-latte" | "latte" | "light" => {
            ("catppuccin", "catppuccin-latte")
        }
        "tokyo-night" | "tokyonight" | "tokyo-night-day" | "tokyo-day" | "tokyonight-day" => {
            ("tokyo-night", "tokyo-night-day")
        }
        "gruvbox" | "gruvbox-dark" | "gruvbox-light" => ("gruvbox", "gruvbox-light"),
        "one-dark" | "onedark" | "one-light" | "onelight" => ("one-dark", "one-light"),
        "solarized" | "solarized-dark" | "solarized-light" => ("solarized", "solarized-light"),
        "kanagawa" | "kanagawa-lotus" | "lotus" => ("kanagawa", "kanagawa-lotus"),
        "rose-pine" | "rosepine" | "rose-pine-dawn" | "rosepine-dawn" | "dawn" => {
            ("rose-pine", "rose-pine-dawn")
        }
        _ => return (name.to_string(), name.to_string()),
    };
    (dark.to_string(), light.to_string())
}

// herdr's config lives at $HERDR_CONFIG_PATH, else $XDG_CONFIG_HOME/herdr/
// config.toml (~/.config/herdr/config.toml). dirs::config_dir() honors XDG.
fn herdr_config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HERDR_CONFIG_PATH") {
        return Some(PathBuf::from(path));
    }
    dirs::config_dir().map(|d| d.join("herdr").join("config.toml"))
}

// Read the active herdr theme from its config.toml and map it onto clui's
// palette. `light_bg` drives herdr's auto_switch (true = light). Returns None
// when herdr has no readable config file, so herdr mode falls back to the
// system palette. Re-read on each check so live config edits follow.
fn read_herdr_theme(light_bg: bool) -> Option<Theme> {
    let raw = std::fs::read_to_string(herdr_config_path()?).ok()?;
    Some(herdr_theme_from_config(&raw, light_bg))
}

// Resolve herdr's `[theme]` table to a clui Theme, mirroring herdr's
// resolve_effective_theme: auto_switch picks the light/dark variant (falling
// back to the configured theme's sibling), otherwise the named theme wins;
// unknown names fall back to catppuccin; [theme.custom] overrides apply on top.
fn herdr_theme_from_config(raw: &str, light_bg: bool) -> Theme {
    let value = raw.parse::<toml::Value>().ok();
    let theme = value.as_ref().and_then(|v| v.get("theme"));
    let field = |key: &str| theme.and_then(|t| t.get(key)).and_then(|v| v.as_str());
    let auto_switch = theme
        .and_then(|t| t.get("auto_switch"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let manual = field("name").unwrap_or("catppuccin");

    let name = if auto_switch {
        let (dark, light) = herdr_sibling_names(manual);
        if light_bg {
            field("light_name").map(str::to_string).unwrap_or(light)
        } else {
            field("dark_name").map(str::to_string).unwrap_or(dark)
        }
    } else {
        manual.to_string()
    };

    let mut colors = herdr_palette_from_name(&name)
        .or_else(|| herdr_palette_from_name("catppuccin"))
        .expect("catppuccin is a known herdr theme");

    if let Some(custom) = theme.and_then(|t| t.get("custom")) {
        let over = |key: &str| custom.get(key).and_then(|v| v.as_str()).map(parse_herdr_color);
        if let Some(v) = over("accent") {
            colors.accent = v;
        }
        if let Some(v) = over("surface0") {
            colors.surface0 = v;
        }
        if let Some(v) = over("surface1") {
            colors.surface1 = v;
        }
        if let Some(v) = over("overlay0") {
            colors.overlay0 = v;
        }
        if let Some(v) = over("text") {
            colors.text = v;
        }
        if let Some(v) = over("yellow") {
            colors.yellow = v;
        }
        if let Some(v) = over("red") {
            colors.red = v;
        }
    }

    herdr_to_theme(colors)
}

// Parse a color string the way herdr does: hex (#rrggbb, #rgb), rgb(r,g,b),
// named colors, and reset aliases. Unknown strings default to cyan, matching
// herdr's parse_color fallback.
fn parse_herdr_color(s: &str) -> Color {
    let s = s.trim().to_lowercase();
    if matches!(s.as_str(), "reset" | "default" | "none" | "transparent") {
        return Color::Reset;
    }
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 {
            if let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..2], 16),
                u8::from_str_radix(&hex[2..4], 16),
                u8::from_str_radix(&hex[4..6], 16),
            ) {
                return Color::Rgb(r, g, b);
            }
        } else if hex.len() == 3 {
            let d: Vec<u8> = hex
                .chars()
                .filter_map(|c| u8::from_str_radix(&c.to_string(), 16).ok())
                .collect();
            if d.len() == 3 {
                return Color::Rgb(d[0] * 17, d[1] * 17, d[2] * 17);
            }
        }
    }
    if let Some(inner) = s.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').collect();
        if parts.len() == 3 {
            if let (Ok(r), Ok(g), Ok(b)) = (
                parts[0].trim().parse::<u8>(),
                parts[1].trim().parse::<u8>(),
                parts[2].trim().parse::<u8>(),
            ) {
                return Color::Rgb(r, g, b);
            }
        }
    }
    match s.as_str() {
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" | "purple" => Color::Magenta,
        "cyan" => Color::Cyan,
        "white" => Color::White,
        "gray" | "grey" => Color::Gray,
        "darkgray" | "darkgrey" => Color::DarkGray,
        "lightred" => Color::LightRed,
        "lightgreen" => Color::LightGreen,
        "lightyellow" => Color::LightYellow,
        "lightblue" => Color::LightBlue,
        "lightmagenta" => Color::LightMagenta,
        "lightcyan" => Color::LightCyan,
        _ => Color::Cyan,
    }
}

#[derive(Clone, Debug)]
struct UsageBlock {
    percent_used: f64,
    resets_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default)]
struct ClaudeUsage {
    five_hour: Option<UsageBlock>,
    seven_day: Option<UsageBlock>,
    seven_day_opus: Option<UsageBlock>,
}

#[derive(Clone, Debug, Default)]
struct CodexUsage {
    session: Option<UsageBlock>,
    weekly: Option<UsageBlock>,
    plan: Option<String>,
}

enum Msg {
    Claude(Result<ClaudeUsage, PollError>),
    Codex(Result<CodexUsage, PollError>),
}

// A failed poll, with enough structure for the UI to decide how loudly to
// report it (rate limits are routine and shown dimly; real errors in red).
#[derive(Clone)]
struct PollError {
    message: String,
    rate_limited: bool,
    retry_in: Duration,
}

struct FetchFailure {
    message: String,
    rate_limited: bool,
    retry_after: Option<Duration>,
}

impl FetchFailure {
    fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            rate_limited: false,
            retry_after: None,
        }
    }
}

fn failure_from_ureq(e: ureq::Error) -> FetchFailure {
    match e {
        ureq::Error::Status(429, resp) => FetchFailure {
            message: "Rate limited (HTTP 429)".into(),
            rate_limited: true,
            retry_after: resp
                .header("retry-after")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(Duration::from_secs),
        },
        ureq::Error::Status(code, _) => {
            FetchFailure::other(format!("Failed to load usage data: HTTP {code}"))
        }
        other => FetchFailure::other(format!("Failed to load usage data: {other}")),
    }
}

// ---------- Claude ----------

fn claude_token_from_json(raw: &str) -> Option<String> {
    let json = serde_json::from_str::<serde_json::Value>(raw).ok()?;
    let token = json
        .pointer("/claudeAiOauth/accessToken")?
        .as_str()?
        .to_string();
    token.starts_with("sk-ant-oat").then_some(token)
}

fn read_claude_token() -> Result<String, String> {
    let path = dirs::home_dir()
        .ok_or("no home directory")?
        .join(".claude/.credentials.json");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Some(token) = claude_token_from_json(&raw) {
            return Ok(token);
        }
    }
    // Fallback: GNOME keyring.
    if let Ok(out) = std::process::Command::new("secret-tool")
        .args(["lookup", "service", "Claude Code"])
        .output()
    {
        if out.status.success() {
            if let Some(token) = claude_token_from_json(String::from_utf8_lossy(&out.stdout).trim())
            {
                return Ok(token);
            }
        }
    }
    Err("Not available. Make sure you're logged in to Claude Code.".into())
}

fn parse_claude_block(value: Option<&serde_json::Value>) -> Option<UsageBlock> {
    let v = value?;
    let percent_used = v.get("utilization")?.as_f64()?;
    let resets_at = v
        .get("resets_at")
        .and_then(|r| r.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));
    Some(UsageBlock {
        percent_used,
        resets_at,
    })
}

fn fetch_claude() -> Result<ClaudeUsage, FetchFailure> {
    let token = read_claude_token().map_err(FetchFailure::other)?;
    let resp = ureq::get("https://api.anthropic.com/api/oauth/usage")
        .set("Content-Type", "application/json")
        .set("User-Agent", USER_AGENT)
        .set("Authorization", &format!("Bearer {token}"))
        .set("anthropic-beta", "oauth-2025-04-20")
        .timeout(Duration::from_secs(10))
        .call()
        .map_err(failure_from_ureq)?;
    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| FetchFailure::other(format!("Failed to load usage data: {e}")))?;
    Ok(ClaudeUsage {
        five_hour: parse_claude_block(json.get("five_hour")),
        seven_day: parse_claude_block(json.get("seven_day")),
        seven_day_opus: parse_claude_block(json.get("seven_day_opus")),
    })
}

// ---------- Codex (same flow as CodexBar's CodexOAuthUsageFetcher) ----------

fn codex_auth_path() -> PathBuf {
    std::env::var("CODEX_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".codex"))
        .join("auth.json")
}

fn parse_codex_window(value: Option<&serde_json::Value>) -> Option<(i64, UsageBlock)> {
    let v = value?;
    let percent_used = v.get("used_percent")?.as_f64()?;
    let window_secs = v
        .get("limit_window_seconds")
        .and_then(|w| w.as_i64())
        .unwrap_or(0);
    let resets_at = v
        .get("reset_at")
        .and_then(|r| r.as_i64())
        .and_then(DateTime::from_timestamp_secs);
    Some((
        window_secs,
        UsageBlock {
            percent_used,
            resets_at,
        },
    ))
}

enum CodexFetchError {
    Unauthorized,
    Failure(FetchFailure),
}

impl CodexFetchError {
    fn into_failure(self) -> FetchFailure {
        match self {
            CodexFetchError::Unauthorized => {
                FetchFailure::other("Unauthorized. Run `codex` to re-authenticate.")
            }
            CodexFetchError::Failure(f) => f,
        }
    }
}

fn request_codex_usage(
    token: &str,
    account_id: Option<&str>,
) -> Result<CodexUsage, CodexFetchError> {
    let mut req = ureq::get(CODEX_USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Accept", "application/json")
        .set("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(10));
    if let Some(account) = account_id.filter(|a| !a.is_empty()) {
        req = req.set("ChatGPT-Account-Id", account);
    }
    let resp = req.call().map_err(|e| match e {
        ureq::Error::Status(401 | 403, _) => CodexFetchError::Unauthorized,
        other => CodexFetchError::Failure(failure_from_ureq(other)),
    })?;
    let json: serde_json::Value = resp.into_json().map_err(|e| {
        CodexFetchError::Failure(FetchFailure::other(format!(
            "Failed to load usage data: {e}"
        )))
    })?;

    // Smaller window is the 5h session, larger the weekly (CodexBar's normalizer).
    let mut windows: Vec<(i64, UsageBlock)> = [
        parse_codex_window(json.pointer("/rate_limit/primary_window")),
        parse_codex_window(json.pointer("/rate_limit/secondary_window")),
    ]
    .into_iter()
    .flatten()
    .collect();
    windows.sort_by_key(|(secs, _)| *secs);

    let mut usage = CodexUsage {
        plan: json
            .get("plan_type")
            .and_then(|p| p.as_str())
            .map(format_codex_plan),
        ..Default::default()
    };
    match windows.len() {
        2 => {
            let mut it = windows.into_iter();
            usage.session = Some(it.next().unwrap().1);
            usage.weekly = Some(it.next().unwrap().1);
        }
        1 => {
            let (secs, block) = windows.pop().unwrap();
            if secs <= 6 * 3600 {
                usage.session = Some(block);
            } else {
                usage.weekly = Some(block);
            }
        }
        _ => {}
    }
    Ok(usage)
}

// CodexBar's CodexPlanFormatting: "pro" → "Pro 20x", "pro_lite" → "Pro 5x", else title case.
fn format_codex_plan(plan: &str) -> String {
    match plan {
        "pro" => "Pro 20x".into(),
        "pro_lite" | "prolite" => "Pro 5x".into(),
        other => other
            .split(['_', ' '])
            .filter(|w| !w.is_empty())
            .map(|w| {
                let mut c = w.chars();
                match c.next() {
                    Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

// POST auth.openai.com/oauth/token and persist new tokens back to auth.json,
// preserving unrelated keys — same behavior as CodexBar's CodexTokenRefresher.
fn refresh_codex_tokens(
    path: &PathBuf,
    auth: &mut serde_json::Value,
) -> Result<String, String> {
    let refresh_token = auth
        .pointer("/tokens/refresh_token")
        .and_then(|v| v.as_str())
        .ok_or("no refresh token in auth.json")?
        .to_string();
    let resp = ureq::post(CODEX_REFRESH_URL)
        .set("Content-Type", "application/json")
        .set("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(10))
        .send_json(serde_json::json!({
            "client_id": CODEX_CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
            "scope": "openid profile email",
        }))
        .map_err(|e| format!("token refresh failed: {e}"))?;
    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("token refresh failed: {e}"))?;
    let access = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or("token refresh returned no access_token")?
        .to_string();
    if let Some(tokens) = auth.get_mut("tokens") {
        tokens["access_token"] = serde_json::Value::String(access.clone());
        for key in ["refresh_token", "id_token"] {
            if let Some(v) = json.get(key).and_then(|v| v.as_str()) {
                tokens[key] = serde_json::Value::String(v.to_string());
            }
        }
    }
    auth["last_refresh"] = serde_json::Value::String(
        Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true),
    );
    if let Ok(serialized) = serde_json::to_string_pretty(auth) {
        let _ = std::fs::write(path, serialized);
    }
    Ok(access)
}

fn fetch_codex() -> Result<CodexUsage, FetchFailure> {
    let path = codex_auth_path();
    let raw = std::fs::read_to_string(&path)
        .map_err(|_| FetchFailure::other("Not available. Run `codex` to sign in."))?;
    let mut auth: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| FetchFailure::other(format!("bad auth.json: {e}")))?;

    // Plain API-key auth: use it directly, no refresh, no account header.
    if let Some(key) = auth
        .get("OPENAI_API_KEY")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return request_codex_usage(key, None).map_err(CodexFetchError::into_failure);
    }

    let mut access = auth
        .pointer("/tokens/access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| FetchFailure::other("Not available. Run `codex` to sign in."))?
        .to_string();
    let account_id = auth
        .pointer("/tokens/account_id")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    // Proactive refresh when last_refresh is missing or older than 8 days (CodexBar policy).
    let stale = auth
        .get("last_refresh")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| Utc::now() - t.with_timezone(&Utc) > chrono::Duration::days(8))
        .unwrap_or(true);
    let mut refreshed = false;
    if stale {
        if let Ok(new_access) = refresh_codex_tokens(&path, &mut auth) {
            access = new_access;
            refreshed = true;
        }
    }

    match request_codex_usage(&access, account_id.as_deref()) {
        Ok(usage) => Ok(usage),
        Err(CodexFetchError::Unauthorized) if !refreshed => {
            let new_access = refresh_codex_tokens(&path, &mut auth).map_err(|_| {
                FetchFailure::other("Unauthorized. Run `codex` to re-authenticate.")
            })?;
            request_codex_usage(&new_access, account_id.as_deref())
                .map_err(CodexFetchError::into_failure)
        }
        Err(e) => Err(e.into_failure()),
    }
}

// ---------- disk cache ----------
// Successful fetches are persisted so a fresh launch paints immediately and,
// while the cache is younger than BASE_INTERVAL, skips the startup request —
// Anthropic rate-limits the usage endpoint aggressively, and restarting the
// TUI shouldn't cost a request.

fn cache_path() -> PathBuf {
    dirs::cache_dir().unwrap_or_default().join("clui/cache.json")
}

fn block_to_json(b: &UsageBlock) -> serde_json::Value {
    let mut o = serde_json::Map::new();
    o.insert("percent_used".into(), b.percent_used.into());
    if let Some(r) = b.resets_at {
        o.insert("resets_at".into(), r.to_rfc3339().into());
    }
    serde_json::Value::Object(o)
}

fn block_from_json(v: Option<&serde_json::Value>) -> Option<UsageBlock> {
    let v = v?;
    Some(UsageBlock {
        percent_used: v.get("percent_used")?.as_f64()?,
        resets_at: v
            .get("resets_at")
            .and_then(|r| r.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc)),
    })
}

fn claude_to_json(u: &ClaudeUsage) -> serde_json::Value {
    let mut o = serde_json::Map::new();
    for (key, block) in [
        ("five_hour", &u.five_hour),
        ("seven_day", &u.seven_day),
        ("seven_day_opus", &u.seven_day_opus),
    ] {
        if let Some(b) = block {
            o.insert(key.into(), block_to_json(b));
        }
    }
    serde_json::Value::Object(o)
}

fn claude_from_json(v: &serde_json::Value) -> ClaudeUsage {
    ClaudeUsage {
        five_hour: block_from_json(v.get("five_hour")),
        seven_day: block_from_json(v.get("seven_day")),
        seven_day_opus: block_from_json(v.get("seven_day_opus")),
    }
}

fn codex_to_json(u: &CodexUsage) -> serde_json::Value {
    let mut o = serde_json::Map::new();
    if let Some(b) = &u.session {
        o.insert("session".into(), block_to_json(b));
    }
    if let Some(b) = &u.weekly {
        o.insert("weekly".into(), block_to_json(b));
    }
    if let Some(p) = &u.plan {
        o.insert("plan".into(), p.clone().into());
    }
    serde_json::Value::Object(o)
}

fn codex_from_json(v: &serde_json::Value) -> CodexUsage {
    CodexUsage {
        session: block_from_json(v.get("session")),
        weekly: block_from_json(v.get("weekly")),
        plan: v.get("plan").and_then(|p| p.as_str()).map(str::to_string),
    }
}

struct Cached<T> {
    data: T,
    fetched_at: DateTime<Utc>,
}

struct DiskCache {
    path: PathBuf,
    root: serde_json::Value,
}

impl DiskCache {
    fn load() -> Self {
        let path = cache_path();
        let root = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .filter(|v| v.is_object())
            .unwrap_or_else(|| serde_json::json!({}));
        Self { path, root }
    }

    fn provider<T>(&self, key: &str, parse: impl Fn(&serde_json::Value) -> T) -> Option<Cached<T>> {
        let v = self.root.get(key)?;
        let fetched_at = v
            .get("fetched_at")?
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())?
            .with_timezone(&Utc);
        let age = (Utc::now() - fetched_at).to_std().unwrap_or(Duration::ZERO);
        (age <= CACHE_MAX_AGE).then(|| Cached {
            data: parse(v),
            fetched_at,
        })
    }

    fn store(&mut self, key: &str, mut value: serde_json::Value) {
        value["fetched_at"] = Utc::now().to_rfc3339().into();
        self.root[key] = value;
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(raw) = serde_json::to_string(&self.root) {
            let _ = std::fs::write(&self.path, raw);
        }
    }
}

// Hold the first fetch until the cached result turns BASE_INTERVAL old.
fn startup_delay(fetched_at: Option<DateTime<Utc>>) -> Duration {
    let Some(t) = fetched_at else {
        return Duration::ZERO;
    };
    match (Utc::now() - t).to_std() {
        Ok(age) => BASE_INTERVAL.saturating_sub(age),
        Err(_) => Duration::ZERO, // timestamp in the future: clock skew, just fetch
    }
}

// ---------- formatting ----------

// "45m" / "2h 30m".
fn format_time_remaining(reset: DateTime<Utc>) -> String {
    let mins = (reset - Utc::now()).num_minutes().max(0);
    if mins < 60 {
        format!("{mins}m")
    } else {
        format!("{}h {}m", mins / 60, mins % 60)
    }
}

// "14:30" / "Tomorrow 14:30" / "Wed 14:30" / "Dec 24 14:30".
fn format_reset_date(reset: DateTime<Utc>) -> String {
    let local = reset.with_timezone(&Local);
    let now = Local::now();
    let days = (local.date_naive() - now.date_naive()).num_days();
    let time = local.format("%H:%M");
    if days <= 0 {
        format!("{time}")
    } else if days == 1 {
        format!("Tomorrow {time}")
    } else if days < 7 {
        format!("{} {time}", local.format("%a"))
    } else {
        format!("{} {} {time}", local.format("%b"), local.day())
    }
}

// Percent of the 7-day window ending at `reset` that has elapsed.
fn week_progress_percent(reset: DateTime<Utc>) -> i64 {
    let now = Utc::now();
    let week = chrono::Duration::days(7);
    let week_ms = week.num_milliseconds() as f64;
    if now > reset {
        (((now - reset).num_milliseconds() as f64 / week_ms) * 100.0).round() as i64
    } else {
        let start = reset - week;
        let pct = ((now - start).num_milliseconds() as f64 / week_ms) * 100.0;
        (pct.round() as i64).clamp(0, 100)
    }
}

// ---------- cards ----------

struct Card {
    label: &'static str,
    subtitle: String,
    percent: f64,
}

fn build_claude_cards(data: &ClaudeUsage) -> Vec<Card> {
    let mut cards = Vec::new();
    if let Some(b) = &data.five_hour {
        cards.push(Card {
            label: "5-Hour Block",
            subtitle: b
                .resets_at
                .map(|r| format!("Resets in {}", format_time_remaining(r)))
                .unwrap_or_default(),
            percent: b.percent_used,
        });
    }
    if let Some(b) = &data.seven_day {
        cards.push(Card {
            label: "7-Day Rolling",
            subtitle: b
                .resets_at
                .map(|r| {
                    format!(
                        "Resets {} · {}% through week",
                        format_reset_date(r),
                        week_progress_percent(r)
                    )
                })
                .unwrap_or_default(),
            percent: b.percent_used,
        });
    }
    if let Some(b) = &data.seven_day_opus {
        cards.push(Card {
            label: "Opus Weekly",
            subtitle: b
                .resets_at
                .map(|r| format!("Resets {}", format_reset_date(r)))
                .unwrap_or_default(),
            percent: b.percent_used,
        });
    }
    cards
}

fn build_codex_cards(data: &CodexUsage) -> Vec<Card> {
    let mut cards = Vec::new();
    if let Some(b) = &data.session {
        cards.push(Card {
            label: "Session",
            subtitle: b
                .resets_at
                .map(|r| format!("Resets in {}", format_time_remaining(r)))
                .unwrap_or_default(),
            percent: b.percent_used,
        });
    }
    if let Some(b) = &data.weekly {
        cards.push(Card {
            label: "Weekly",
            subtitle: b
                .resets_at
                .map(|r| format!("Resets {}", format_reset_date(r)))
                .unwrap_or_default(),
            percent: b.percent_used,
        });
    }
    cards
}

// ---------- rendering ----------

fn render_gauge(frame: &mut Frame, area: Rect, percent: f64, color: Color, ring_bg: Color) {
    let canvas = Canvas::default()
        .marker(Marker::Braille)
        .x_bounds([-1.15, 1.15])
        .y_bounds([-1.15, 1.15])
        .paint(move |ctx| {
            // Fill the whole annulus by testing every Braille dot (2x4 per cell)
            // against it, so ring cells render fully set instead of as sparse dots.
            let (r_inner, r_outer) = (0.78, 1.0);
            let sweep = (percent.clamp(0.0, 100.0) / 100.0) * 360.0;
            let dots_x = area.width as usize * 2;
            let dots_y = area.height as usize * 4;
            let mut bg: Vec<(f64, f64)> = Vec::new();
            let mut fg: Vec<(f64, f64)> = Vec::new();
            for iy in 0..dots_y {
                let y = -1.15 + (iy as f64 + 0.5) * 2.3 / dots_y as f64;
                for ix in 0..dots_x {
                    let x = -1.15 + (ix as f64 + 0.5) * 2.3 / dots_x as f64;
                    let r = (x * x + y * y).sqrt();
                    if !(r_inner..=r_outer).contains(&r) {
                        continue;
                    }
                    // degrees clockwise from 12 o'clock
                    let t = x.atan2(y).to_degrees().rem_euclid(360.0);
                    if t < sweep {
                        fg.push((x, y));
                    } else {
                        bg.push((x, y));
                    }
                }
            }
            ctx.draw(&Points {
                coords: &bg,
                color: ring_bg,
            });
            ctx.draw(&Points { coords: &fg, color });
        });
    frame.render_widget(canvas, area);

    // Percentage centered in the ring's hole.
    let text = format!("{:.0}%", percent);
    let w = (text.len() as u16).min(area.width);
    let label_area = Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + area.height / 2,
        width: w,
        height: 1,
    };
    frame.render_widget(
        Paragraph::new(text).style(Style::default().fg(color).add_modifier(Modifier::BOLD)),
        label_area,
    );
}

fn render_card(frame: &mut Frame, area: Rect, card: &Card, theme: &Theme) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.border));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 10 || inner.height < 3 {
        return;
    }

    // Square-ish gauge on the left (2 cols ≈ 1 row in terminal cells), text on the right.
    // Pin the rect to that 2:1 ratio — Braille dots are 2x4 per cell, so 2:1 in cells
    // is square in dot space — and center it vertically so narrow terminals (tall
    // cards) get a circle instead of a stretched ellipse.
    let gauge_w = (inner.height * 2).clamp(8, inner.width / 2);
    let gauge_h = (gauge_w / 2).max(4).min(inner.height);
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(gauge_w),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(inner);

    let gauge_area = Rect {
        x: chunks[0].x,
        y: inner.y + (inner.height - gauge_h) / 2,
        width: chunks[0].width,
        height: gauge_h,
    };
    render_gauge(
        frame,
        gauge_area,
        card.percent,
        theme.gauge_color(card.percent),
        theme.ring_bg,
    );

    let text_area = chunks[2];
    let pad = text_area.height.saturating_sub(3) / 2;
    let mut lines: Vec<Line> = (0..pad).map(|_| Line::raw("")).collect();
    lines.push(Line::from(Span::styled(
        card.label,
        Style::default().add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        card.subtitle.clone(),
        Style::default().fg(theme.dim),
    )));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), text_area);
}

enum Row {
    Title(Line<'static>),
    Cards(Vec<Card>),
    Notice(String, Color),
}

struct Provider {
    error: Option<PollError>,
    cards: Option<Vec<Card>>,
    title: Line<'static>,
}

fn provider_rows(p: Provider, rows: &mut Vec<Row>, theme: &Theme) {
    let mut title = p.title;
    if p.cards.is_some() {
        if let Some(err) = &p.error {
            // Stale data stays up; note the failed refresh quietly in dim —
            // retries are routine and shouldn't read like alarms.
            let note = if err.rate_limited {
                format!("  · rate limited, retrying in {}", format_delay(err.retry_in))
            } else {
                format!("  · refresh failed, retrying in {}", format_delay(err.retry_in))
            };
            title.push_span(Span::styled(note, Style::default().fg(theme.dim)));
        }
    }
    rows.push(Row::Title(title));
    match (p.cards, p.error) {
        (Some(cards), _) if cards.is_empty() => {
            rows.push(Row::Notice("No usage limits reported.".into(), theme.dim));
        }
        (Some(cards), _) => {
            let mut cards = cards;
            while !cards.is_empty() {
                let rest = cards.split_off(cards.len().min(2));
                rows.push(Row::Cards(cards));
                cards = rest;
            }
        }
        (None, Some(err)) if err.rate_limited => rows.push(Row::Notice(
            format!("Rate limited — retrying in {}", format_delay(err.retry_in)),
            theme.dim,
        )),
        (None, Some(err)) => rows.push(Row::Notice(err.message, theme.error)),
        (None, None) => rows.push(Row::Notice("Loading…".into(), theme.dim)),
    }
}

struct App {
    claude: Option<ClaudeUsage>,
    claude_error: Option<PollError>,
    codex: Option<CodexUsage>,
    codex_error: Option<PollError>,
    last_updated: Option<DateTime<Local>>,
    theme: Theme,
    // Last detected terminal background (true = light). Drives Auto and herdr
    // auto_switch; held even while a light/dark mode is pinned.
    light_bg: bool,
    // The selected theme mode, cycled with `t` (or set by `--theme`).
    mode: ThemeMode,
}

fn render_app(frame: &mut Frame, app: &App) {
    let theme = &app.theme;
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(frame.area());

    let codex_title = match app.codex.as_ref().and_then(|c| c.plan.as_deref()) {
        Some(plan) => Line::from(vec![
            Span::styled(" Codex ", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(format!("· {plan}"), Style::default().fg(theme.dim)),
        ]),
        None => Line::from(Span::styled(
            " Codex",
            Style::default().add_modifier(Modifier::BOLD),
        )),
    };

    let mut rows = Vec::new();
    provider_rows(
        Provider {
            cards: app.claude.as_ref().map(build_claude_cards),
            error: app.claude_error.clone(),
            title: Line::from(vec![
                Span::styled(
                    " Claude Code ",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled("· Usage Limits", Style::default().fg(theme.dim)),
            ]),
        },
        &mut rows,
        theme,
    );
    provider_rows(
        Provider {
            cards: app.codex.as_ref().map(build_codex_cards),
            error: app.codex_error.clone(),
            title: codex_title,
        },
        &mut rows,
        theme,
    );

    // Card height is capped by what the gauge can use: gauge width maxes out at
    // half the card's inner width, so rows taller than that are dead space.
    // Shrink evenly instead when the terminal is too short for the cap.
    let card_inner_w = (outer[0].width / 2).saturating_sub(2);
    let ideal_card_h = (card_inner_w / 4 + 2).max(8);
    let fixed_h: u16 = rows
        .iter()
        .map(|r| match r {
            Row::Title(_) => 1,
            Row::Cards(_) => 0,
            Row::Notice(..) => 3,
        })
        .sum();
    let card_rows = rows.iter().filter(|r| matches!(r, Row::Cards(_))).count() as u16;
    let card_h = if card_rows > 0 {
        ideal_card_h.min(outer[0].height.saturating_sub(fixed_h) / card_rows)
    } else {
        0
    };

    let mut constraints: Vec<Constraint> = rows
        .iter()
        .map(|r| match r {
            Row::Title(_) => Constraint::Length(1),
            Row::Cards(_) => Constraint::Length(card_h),
            Row::Notice(..) => Constraint::Length(3),
        })
        .collect();
    constraints.push(Constraint::Min(0)); // leftover space falls below the cards
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(outer[0]);

    for (row, chunk) in rows.into_iter().zip(chunks.iter()) {
        match row {
            Row::Title(line) => frame.render_widget(Paragraph::new(line), *chunk),
            Row::Cards(cards) => {
                let cols = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .split(*chunk);
                for (i, card) in cards.iter().enumerate() {
                    render_card(frame, cols[i], card, theme);
                }
            }
            Row::Notice(text, color) => frame.render_widget(
                Paragraph::new(text)
                    .style(Style::default().fg(color))
                    .wrap(Wrap { trim: true })
                    .alignment(Alignment::Center),
                *chunk,
            ),
        }
    }

    let mut footer = vec![
        Span::styled(" q ", Style::default().fg(theme.accent)),
        Span::styled("quit  ", Style::default().fg(theme.dim)),
        Span::styled("r ", Style::default().fg(theme.accent)),
        Span::styled("refresh  ", Style::default().fg(theme.dim)),
        Span::styled("t ", Style::default().fg(theme.accent)),
        Span::styled(
            format!("theme:{}", app.mode.label()),
            Style::default().fg(theme.dim),
        ),
    ];
    if let Some(t) = app.last_updated {
        // Cached results can predate today; include the date when they do.
        let stamp = if t.date_naive() == Local::now().date_naive() {
            t.format("%H:%M:%S").to_string()
        } else {
            format!("{} {} {}", t.format("%b"), t.day(), t.format("%H:%M"))
        };
        footer.push(Span::styled(
            format!("  ·  updated {stamp}"),
            Style::default().fg(theme.dim),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(footer)), outer[1]);
}

// Per-provider schedule: 60s cadence normally; on HTTP 429 back off
// exponentially (up to 15 min), honoring Retry-After when the server sends one.
struct Poller {
    next: Instant,
    backoff: Duration,
    rate_limited: bool,
    last_attempt: Option<Instant>,
}

impl Poller {
    // A fresh disk cache pushes the first fetch out via `initial_delay`.
    fn new(initial_delay: Duration) -> Self {
        Self {
            next: Instant::now() + initial_delay,
            backoff: BASE_INTERVAL,
            rate_limited: false,
            last_attempt: None,
        }
    }

    fn poll<T>(&mut self, fetch: impl FnOnce() -> Result<T, FetchFailure>) -> Option<Result<T, PollError>> {
        if Instant::now() < self.next {
            return None;
        }
        self.last_attempt = Some(Instant::now());
        match fetch() {
            Ok(data) => {
                self.backoff = BASE_INTERVAL;
                self.rate_limited = false;
                self.next = Instant::now() + BASE_INTERVAL;
                Some(Ok(data))
            }
            Err(failure) => {
                self.rate_limited = failure.rate_limited;
                let delay = if failure.rate_limited {
                    self.backoff = (self.backoff * 2).min(MAX_BACKOFF);
                    self.backoff.max(failure.retry_after.unwrap_or(Duration::ZERO))
                } else {
                    self.backoff = BASE_INTERVAL;
                    BASE_INTERVAL
                };
                self.next = Instant::now() + delay;
                Some(Err(PollError {
                    message: failure.message,
                    rate_limited: failure.rate_limited,
                    retry_in: delay,
                }))
            }
        }
    }

    // Manual refresh: pull the next fetch forward, but never bypass a 429
    // backoff and never fire more often than MANUAL_SPACING.
    fn request_now(&mut self) {
        if self.rate_limited {
            return;
        }
        let earliest = self
            .last_attempt
            .map(|t| t + MANUAL_SPACING)
            .unwrap_or_else(Instant::now)
            .max(Instant::now());
        self.next = self.next.min(earliest);
    }
}

fn format_delay(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 120 {
        format!("{secs}s")
    } else {
        format!("{}m", secs.div_ceil(60))
    }
}

// ---------- cli ----------

const HELP: &str = "\
clui — TUI for Claude Code and Codex usage limits

USAGE
  clui [OPTIONS]

OPTIONS
  -h, --help            Show this help
  -V, --version         Show version
      --theme <MODE>    Force the palette: auto (default), light, dark, or herdr

KEYS
  q/Esc quit · r refresh · t cycle theme (auto → light → dark → herdr)

In the system modes (auto/light/dark) the palette is clui's own light/dark
design. Auto adapts to the terminal background, queried at startup and every
couple of seconds while running, so live dark/light toggles follow. Inside
lasso the background is read from its settings file (lasso answers no color
query). Other terminals that drop the query leave it stuck on dark — use `t`
or `--theme light` to pin the palette by hand.

The herdr mode instead matches your active herdr theme, read from herdr's
config ($HERDR_CONFIG_PATH, else ~/.config/herdr/config.toml). It follows
herdr's auto_switch and any [theme.custom] overrides, and falls back to the
system palette when no herdr config is found.
";

// Returns the selected theme mode (Auto unless --theme overrides it).
fn parse_cli() -> Result<ThemeMode, String> {
    let mut args = std::env::args().skip(1);
    let mut mode = ThemeMode::Auto;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("clui {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--theme" => {
                let val = args
                    .next()
                    .ok_or("`--theme` needs a value (auto|light|dark|herdr)")?;
                mode = match val.as_str() {
                    "auto" => ThemeMode::Auto,
                    "light" => ThemeMode::Light,
                    "dark" => ThemeMode::Dark,
                    "herdr" => ThemeMode::Herdr,
                    other => {
                        return Err(format!("invalid --theme `{other}` (auto|light|dark|herdr)"))
                    }
                };
            }
            other => return Err(format!("unknown argument `{other}` (try --help)")),
        }
    }
    Ok(mode)
}

// Reads lasso's persisted theme from ~/.lasso/settings.json (the `theme.resolved`
// field, "light" or "dark"). lasso runs its terminals through ttyd + tmux and
// answers no OSC 10/11 color query, so this file — which lasso maintains for
// exactly this purpose ("external tools … read the live light/dark state") — is
// the only reliable signal there. Re-read each check so live theme toggles
// follow. Some(true) = light, Some(false) = dark, None = not in lasso / no read.
fn lasso_background() -> Option<bool> {
    // Only consult the file when we're actually inside lasso.
    std::env::var_os("LASSO_TAB_ID")?;
    let dir = std::env::var_os("LASSO_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".lasso")))?;
    let raw = std::fs::read_to_string(dir.join("settings.json")).ok()?;
    parse_lasso_resolved(&raw)
}

// Pulls light/dark from lasso's settings.json body: { "theme": { "resolved":
// "light"|"dark", … }, … }. Some(true) = light, Some(false) = dark.
fn parse_lasso_resolved(raw: &str) -> Option<bool> {
    let json = serde_json::from_str::<serde_json::Value>(raw).ok()?;
    match json.get("theme")?.get("resolved")?.as_str()? {
        "light" => Some(true),
        "dark" => Some(false),
        _ => None,
    }
}

// Best-effort terminal background: lasso's persisted theme wins when present,
// otherwise ask the terminal directly (OSC 10/11 with env fallbacks, via
// terminal-colorsaurus). Some(true) = light, Some(false) = dark, None = no
// answer. Terminals without color queries fail fast (DA1 fallback), so the
// timeout is only hit when nothing responds at all.
fn query_background(timeout: Duration) -> Option<bool> {
    if let Some(light) = lasso_background() {
        return Some(light);
    }
    use terminal_colorsaurus::{theme_mode, QueryOptions, ThemeMode};
    let mut opts = QueryOptions::default();
    opts.timeout = timeout;
    match theme_mode(opts) {
        Ok(ThemeMode::Light) => Some(true),
        Ok(ThemeMode::Dark) => Some(false),
        Err(_) => None,
    }
}

fn main() -> io::Result<()> {
    let mode = match parse_cli() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("clui: {e}");
            std::process::exit(2);
        }
    };
    // Pinned light/dark fixes the background; auto and herdr detect it (herdr's
    // auto_switch needs it, and it seeds the value for a later switch to auto).
    let light_bg = match mode {
        ThemeMode::Light => true,
        ThemeMode::Dark => false,
        _ => query_background(Duration::from_secs(1)) == Some(true),
    };

    // Seed the UI from the disk cache so a fresh launch paints immediately
    // and doesn't spend a request while the cached data is still fresh.
    let mut cache = DiskCache::load();
    let claude_cached = cache.provider("claude", claude_from_json);
    let codex_cached = cache.provider("codex", codex_from_json);
    let claude_delay = startup_delay(claude_cached.as_ref().map(|c| c.fetched_at));
    let codex_delay = startup_delay(codex_cached.as_ref().map(|c| c.fetched_at));
    let cached_at = claude_cached
        .as_ref()
        .map(|c| c.fetched_at)
        .into_iter()
        .chain(codex_cached.as_ref().map(|c| c.fetched_at))
        .max();
    let claude_seed = claude_cached.map(|c| c.data);
    let codex_seed = codex_cached.map(|c| c.data);

    let (tx_msg, rx_msg) = mpsc::channel::<Msg>();
    let (tx_cmd, rx_cmd) = mpsc::channel::<()>();
    thread::spawn(move || {
        let mut claude = Poller::new(claude_delay);
        let mut codex = Poller::new(codex_delay);
        loop {
            if let Some(result) = claude.poll(fetch_claude) {
                if let Ok(data) = &result {
                    cache.store("claude", claude_to_json(data));
                }
                if tx_msg.send(Msg::Claude(result)).is_err() {
                    return;
                }
            }
            if let Some(result) = codex.poll(fetch_codex) {
                if let Ok(data) = &result {
                    cache.store("codex", codex_to_json(data));
                }
                if tx_msg.send(Msg::Codex(result)).is_err() {
                    return;
                }
            }
            let sleep = claude
                .next
                .min(codex.next)
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(100));
            match rx_cmd.recv_timeout(sleep) {
                Ok(()) => {
                    claude.request_now();
                    codex.request_now();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    });

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;

    let mut app = App {
        claude: claude_seed,
        claude_error: None,
        codex: codex_seed,
        codex_error: None,
        last_updated: cached_at.map(|t| t.with_timezone(&Local)),
        theme: compute_theme(mode, light_bg),
        light_bg,
        mode,
    };

    let mut next_bg_check = Instant::now() + BG_CHECK_INTERVAL;
    let result = loop {
        let mut fresh_data = false;
        while let Ok(msg) = rx_msg.try_recv() {
            fresh_data = true;
            match msg {
                Msg::Claude(Ok(data)) => {
                    app.claude = Some(data);
                    app.claude_error = None;
                    app.last_updated = Some(Local::now());
                }
                Msg::Claude(Err(e)) => app.claude_error = Some(e),
                Msg::Codex(Ok(data)) => {
                    app.codex = Some(data);
                    app.codex_error = None;
                    app.last_updated = Some(Local::now());
                }
                Msg::Codex(Err(e)) => app.codex_error = Some(e),
            }
        }

        // Follow live dark/light toggles. Queries run here, between event
        // polls on this same thread, so the OSC reply can't be eaten by
        // crossterm's event reader. Checks continue even when the startup
        // query went unanswered: under tmux the answer appears only once
        // tmux learns the client's colors, which can be well after we start
        // (lasso prewarms tmux sessions before any client attaches). Failed
        // checks are cheap — terminals answer DA1 promptly even when they
        // ignore color queries.
        if app.mode.follows_background() && Instant::now() >= next_bg_check {
            next_bg_check = Instant::now() + BG_CHECK_INTERVAL;
            if let Some(light) = query_background(BG_CHECK_TIMEOUT) {
                app.light_bg = light;
            }
            // Recompute every tick: catches background flips (auto) and live
            // edits to herdr's config or its auto_switch (herdr). Only repaint
            // when the resolved palette actually changes.
            let theme = compute_theme(app.mode, app.light_bg);
            if theme != app.theme {
                app.theme = theme;
                let _ = terminal.clear();
            }
        }

        // Full repaint on new data: shells (e.g. starship init) can write to the tty
        // right after startup, clobbering the first frame; diffs alone never recover.
        if fresh_data {
            let _ = terminal.clear();
        }
        if let Err(e) = terminal.draw(|f| render_app(f, &app)) {
            break Err(e);
        }

        match event::poll(Duration::from_millis(250)) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => break Ok(()),
                    KeyCode::Char('r') => {
                        let _ = terminal.clear();
                        let _ = tx_cmd.send(());
                    }
                    // Cycle auto → light → dark → herdr → auto. The pinned
                    // light/dark modes stop background detection from fighting
                    // the user's choice; it resumes for auto and herdr.
                    KeyCode::Char('t') => {
                        app.mode = app.mode.next();
                        // Re-detect/re-read right away when the new mode tracks
                        // the background (returning to auto, or entering herdr).
                        if app.mode.follows_background() {
                            next_bg_check = Instant::now();
                        }
                        app.theme = compute_theme(app.mode, app.light_bg);
                        let _ = terminal.clear();
                    }
                    _ => {}
                },
                Ok(_) => {}
                Err(e) => break Err(e),
            },
            Ok(false) => {}
            Err(e) => break Err(e),
        }
    };

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lasso_resolved_maps_light_and_dark() {
        let light = r#"{"theme":{"mode":"system","resolved":"light","palette":"onyx"}}"#;
        let dark = r#"{"theme":{"mode":"system","resolved":"dark","palette":"onyx"}}"#;
        assert_eq!(parse_lasso_resolved(light), Some(true));
        assert_eq!(parse_lasso_resolved(dark), Some(false));
    }

    #[test]
    fn lasso_resolved_handles_missing_or_bad() {
        assert_eq!(parse_lasso_resolved("not json"), None);
        assert_eq!(parse_lasso_resolved("{}"), None);
        assert_eq!(parse_lasso_resolved(r#"{"theme":{}}"#), None);
        assert_eq!(parse_lasso_resolved(r#"{"theme":{"resolved":"sepia"}}"#), None);
    }

    // Exercises the whole file path: env gating, LASSO_DIR resolution, read,
    // parse. Uses LASSO_* env vars no other test touches.
    #[test]
    fn lasso_background_reads_settings_file() {
        let dir = std::env::temp_dir().join(format!("clui-lasso-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"theme":{"mode":"light","resolved":"light","palette":"onyx"}}"#,
        )
        .unwrap();
        std::env::set_var("LASSO_DIR", &dir);

        // Outside lasso (no tab id) we must not read the file at all.
        std::env::remove_var("LASSO_TAB_ID");
        assert_eq!(lasso_background(), None);

        // Inside lasso the resolved theme comes through.
        std::env::set_var("LASSO_TAB_ID", "test-tab");
        assert_eq!(lasso_background(), Some(true));

        std::env::remove_var("LASSO_TAB_ID");
        std::env::remove_var("LASSO_DIR");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn herdr_theme_maps_named_palette() {
        // dracula: text #f8f8f2 → gauge_low, red #ff5555 → gauge_high/error.
        let theme = herdr_theme_from_config("[theme]\nname = \"dracula\"\n", false);
        assert_eq!(theme.gauge_low, Color::Rgb(248, 248, 242));
        assert_eq!(theme.gauge_high, Color::Rgb(255, 85, 85));
        assert_eq!(theme.error, Color::Rgb(255, 85, 85));
    }

    #[test]
    fn herdr_theme_auto_switch_picks_variant() {
        // auto_switch with no explicit names → catppuccin (dark) / latte (light).
        let toml = "[theme]\nname = \"catppuccin\"\nauto_switch = true\n";
        assert_eq!(
            herdr_theme_from_config(toml, false).gauge_low,
            Color::Rgb(205, 214, 244) // catppuccin mocha text
        );
        assert_eq!(
            herdr_theme_from_config(toml, true).gauge_low,
            Color::Rgb(76, 79, 105) // catppuccin latte text
        );
    }

    #[test]
    fn herdr_theme_auto_switch_honors_explicit_names() {
        let toml = "[theme]\nauto_switch = true\ndark_name = \"nord\"\nlight_name = \"gruvbox-light\"\n";
        assert_eq!(
            herdr_theme_from_config(toml, false).gauge_high,
            Color::Rgb(191, 97, 106) // nord red
        );
        assert_eq!(
            herdr_theme_from_config(toml, true).gauge_high,
            Color::Rgb(157, 0, 6) // gruvbox-light red
        );
    }

    #[test]
    fn herdr_theme_applies_custom_overrides() {
        let toml = "[theme]\nname = \"nord\"\n\n[theme.custom]\nred = \"#ff0000\"\naccent = \"rgb(1, 2, 3)\"\n";
        let theme = herdr_theme_from_config(toml, false);
        assert_eq!(theme.gauge_high, Color::Rgb(255, 0, 0));
        assert_eq!(theme.error, Color::Rgb(255, 0, 0));
        assert_eq!(theme.accent, Color::Rgb(1, 2, 3));
    }

    #[test]
    fn herdr_theme_falls_back_to_catppuccin() {
        // Unknown name and an empty/missing table both resolve to catppuccin.
        let catppuccin_text = Color::Rgb(205, 214, 244);
        assert_eq!(
            herdr_theme_from_config("[theme]\nname = \"bogus\"\n", false).gauge_low,
            catppuccin_text
        );
        assert_eq!(
            herdr_theme_from_config("", false).gauge_low,
            catppuccin_text
        );
    }
}
