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
const USER_AGENT: &str = concat!("clui/", env!("CARGO_PKG_VERSION"));
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_REFRESH_URL: &str = "https://auth.openai.com/oauth/token";
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const KIMI_USAGE_URL: &str = "https://api.kimi.com/coding/v1/usages";
const KIMI_REFRESH_URL: &str = "https://auth.kimi.com/api/oauth/token";
const KIMI_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";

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
// gauge value reads as *brightness* (black ink) while in range, shifting to
// amber then red as it fills — color encodes the value, not decoration. Fixed
// RGB throughout (named ANSI colors can't be trusted to stay legible across
// terminal palettes). "Printed technical manual" — black ink on warm off-white
// paper.
fn light_theme() -> Theme {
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
    // The premium-model weekly limit (e.g. Fable). Anthropic retired the fixed
    // `seven_day_opus` field for a `weekly_scoped` entry that names its model in
    // scope, so the label travels with the block instead of being hard-coded.
    weekly_scoped: Option<UsageBlock>,
    weekly_scoped_label: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct CodexUsage {
    session: Option<UsageBlock>,
    weekly: Option<UsageBlock>,
    plan: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct KimiUsage {
    five_hour: Option<UsageBlock>,
    five_hour_label: Option<String>,
    weekly: Option<UsageBlock>,
    plan: Option<String>,
}

enum Msg {
    Claude(Result<ClaudeUsage, PollError>),
    Codex(Result<CodexUsage, PollError>),
    Kimi(Result<KimiUsage, PollError>),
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

// Pull the model-scoped weekly limit (e.g. Fable) out of the `limits` array,
// returning its model display name alongside the block. Unlike the top-level
// blocks this entry carries `percent` (an integer) rather than `utilization`.
fn parse_claude_scoped_weekly(json: &serde_json::Value) -> Option<(String, UsageBlock)> {
    let entry = json
        .get("limits")?
        .as_array()?
        .iter()
        .find(|l| l.get("kind").and_then(|k| k.as_str()) == Some("weekly_scoped"))?;
    let percent_used = entry.get("percent")?.as_f64()?;
    let resets_at = entry
        .get("resets_at")
        .and_then(|r| r.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));
    let model = entry
        .pointer("/scope/model/display_name")
        .and_then(|m| m.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Scoped")
        .to_string();
    Some((
        model,
        UsageBlock {
            percent_used,
            resets_at,
        },
    ))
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
    let (weekly_scoped_label, weekly_scoped) = match parse_claude_scoped_weekly(&json) {
        Some((label, block)) => (Some(label), Some(block)),
        None => (None, None),
    };
    Ok(ClaudeUsage {
        five_hour: parse_claude_block(json.get("five_hour")),
        seven_day: parse_claude_block(json.get("seven_day")),
        weekly_scoped,
        weekly_scoped_label,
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

// ---------- Kimi Code ----------
// OAuth device-flow credentials live in ~/.kimi-code/credentials/kimi-code.json.
// Access tokens last ~15 minutes, so most polls reuse the stored token and
// refresh only once expired — rotated tokens are persisted back, since
// refresh tokens are single-use.

fn kimi_creds_path() -> PathBuf {
    std::env::var("KIMI_CODE_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".kimi-code"))
        .join("credentials/kimi-code.json")
}

// POST auth.kimi.com/api/oauth/token (form-encoded) and persist rotated
// tokens back to the credentials file, preserving unrelated keys.
fn refresh_kimi_tokens(
    path: &PathBuf,
    creds: &mut serde_json::Value,
) -> Result<String, FetchFailure> {
    let refresh_token = creds
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| FetchFailure::other("no refresh token in kimi-code.json"))?
        .to_string();
    let resp = ureq::post(KIMI_REFRESH_URL)
        .set("Content-Type", "application/x-www-form-urlencoded")
        .set("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(10))
        .send_string(&format!(
            "client_id={KIMI_CLIENT_ID}&grant_type=refresh_token&refresh_token={}",
            urlencode(&refresh_token)
        ))
        .map_err(failure_from_ureq)?;
    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| FetchFailure::other(format!("token refresh failed: {e}")))?;
    let access = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| FetchFailure::other("token refresh returned no access_token"))?
        .to_string();
    creds["access_token"] = access.clone().into();
    if let Some(rt) = json.get("refresh_token").and_then(|v| v.as_str()) {
        creds["refresh_token"] = rt.into();
    }
    let expires_in = json
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .unwrap_or(900);
    creds["expires_at"] = (Utc::now().timestamp() + expires_in).into();
    if let Ok(serialized) = serde_json::to_string_pretty(creds) {
        let _ = std::fs::write(path, serialized);
    }
    Ok(access)
}

fn urlencode(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => c.to_string(),
            _ => format!("%{:02X}", c as u32),
        })
        .collect()
}

// Payload numbers arrive as strings ("limit": "100"); accept either form.
fn json_num(v: Option<&serde_json::Value>) -> Option<f64> {
    match v? {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn json_rfc3339(v: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    v.and_then(|r| r.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

// "used" may be absent; fall back to limit - remaining (Kimi CLI's toUsageRow).
fn kimi_block(detail: &serde_json::Value) -> Option<UsageBlock> {
    let limit = json_num(detail.get("limit"));
    let used = json_num(detail.get("used")).or_else(|| {
        Some(limit? - json_num(detail.get("remaining"))?)
    })?;
    let percent_used = match limit {
        Some(l) if l > 0.0 => (used / l) * 100.0,
        _ => return None,
    };
    Some(UsageBlock {
        percent_used,
        resets_at: json_rfc3339(detail.get("resetTime")),
    })
}

fn request_kimi_usage(token: &str) -> Result<KimiUsage, FetchFailure> {
    let resp = ureq::get(KIMI_USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Accept", "application/json")
        .set("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(10))
        .call()
        .map_err(failure_from_ureq)?;
    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| FetchFailure::other(format!("Failed to load usage data: {e}")))?;

    let weekly = json.get("usage").and_then(kimi_block);
    // Windowed limits: the widest minute-based window (300 min = 5 hours),
    // labeled like the CLI's limitLabel ("5h limit" / "45m limit").
    let window_item = json
        .get("limits")
        .and_then(|l| l.as_array())
        .into_iter()
        .flatten()
        .filter(|item| {
            item.pointer("/window/timeUnit")
                .and_then(|u| u.as_str())
                .is_some_and(|u| u.contains("MINUTE"))
        })
        .max_by_key(|item| {
            item.pointer("/window/duration")
                .and_then(|d| d.as_i64())
                .unwrap_or(0)
        });
    let five_hour = window_item.and_then(|item| {
        let detail = item.get("detail").unwrap_or(item);
        kimi_block(detail)
    });
    let five_hour_label = five_hour.as_ref().map(|_| {
        window_item
            .and_then(|item| item.pointer("/window/duration").and_then(|d| d.as_i64()))
            .map(kimi_window_label)
            .unwrap_or_else(|| "5h Limit".into())
    });

    Ok(KimiUsage {
        five_hour,
        five_hour_label,
        weekly,
        plan: json
            .pointer("/user/membership/level")
            .and_then(|l| l.as_str())
            .map(format_kimi_level),
    })
}

fn kimi_window_label(minutes: i64) -> String {
    if minutes >= 60 && minutes % 60 == 0 {
        format!("{}h Limit", minutes / 60)
    } else {
        format!("{minutes}m Limit")
    }
}

// "LEVEL_INTERMEDIATE" → "Intermediate".
fn format_kimi_level(level: &str) -> String {
    let stripped = level.strip_prefix("LEVEL_").unwrap_or(level);
    stripped
        .split('_')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn fetch_kimi() -> Result<KimiUsage, FetchFailure> {
    let path = kimi_creds_path();
    let raw = std::fs::read_to_string(&path).map_err(|_| {
        FetchFailure::other("Not available. Run `kimi login` to sign in.")
    })?;
    let mut creds: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| FetchFailure::other(format!("bad kimi-code.json: {e}")))?;

    let expires_at = creds.get("expires_at").and_then(|v| v.as_i64()).unwrap_or(0);
    let token = creds
        .get("access_token")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    match token.filter(|_| Utc::now().timestamp() + 60 < expires_at) {
        Some(t) => match request_kimi_usage(&t) {
            Ok(usage) => Ok(usage),
            Err(f) if !f.rate_limited => {
                // Stored token rejected early — refresh once and retry.
                let t = refresh_kimi_tokens(&path, &mut creds)?;
                request_kimi_usage(&t)
            }
            Err(f) => Err(f),
        },
        None => {
            let t = refresh_kimi_tokens(&path, &mut creds)?;
            request_kimi_usage(&t)
        }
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
        ("weekly_scoped", &u.weekly_scoped),
    ] {
        if let Some(b) = block {
            o.insert(key.into(), block_to_json(b));
        }
    }
    if let Some(l) = &u.weekly_scoped_label {
        o.insert("weekly_scoped_label".into(), l.clone().into());
    }
    serde_json::Value::Object(o)
}

fn claude_from_json(v: &serde_json::Value) -> ClaudeUsage {
    ClaudeUsage {
        five_hour: block_from_json(v.get("five_hour")),
        seven_day: block_from_json(v.get("seven_day")),
        weekly_scoped: block_from_json(v.get("weekly_scoped")),
        weekly_scoped_label: v
            .get("weekly_scoped_label")
            .and_then(|l| l.as_str())
            .map(str::to_string),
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

fn kimi_to_json(u: &KimiUsage) -> serde_json::Value {
    let mut o = serde_json::Map::new();
    if let Some(b) = &u.five_hour {
        o.insert("five_hour".into(), block_to_json(b));
    }
    if let Some(l) = &u.five_hour_label {
        o.insert("five_hour_label".into(), l.clone().into());
    }
    if let Some(b) = &u.weekly {
        o.insert("weekly".into(), block_to_json(b));
    }
    if let Some(p) = &u.plan {
        o.insert("plan".into(), p.clone().into());
    }
    serde_json::Value::Object(o)
}

fn kimi_from_json(v: &serde_json::Value) -> KimiUsage {
    KimiUsage {
        five_hour: block_from_json(v.get("five_hour")),
        five_hour_label: v
            .get("five_hour_label")
            .and_then(|l| l.as_str())
            .map(str::to_string),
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
    label: String,
    subtitle: String,
    percent: f64,
}

fn build_claude_cards(data: &ClaudeUsage) -> Vec<Card> {
    let mut cards = Vec::new();
    if let Some(b) = &data.five_hour {
        cards.push(Card {
            label: "5-Hour Block".into(),
            subtitle: b
                .resets_at
                .map(|r| format!("Resets in {}", format_time_remaining(r)))
                .unwrap_or_default(),
            percent: b.percent_used,
        });
    }
    if let Some(b) = &data.seven_day {
        cards.push(Card {
            label: "7-Day Rolling".into(),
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
    if let Some(b) = &data.weekly_scoped {
        cards.push(Card {
            label: data
                .weekly_scoped_label
                .clone()
                .map(|m| format!("{m} Weekly"))
                .unwrap_or_else(|| "Scoped Weekly".into()),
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
            label: "Session".into(),
            subtitle: b
                .resets_at
                .map(|r| format!("Resets in {}", format_time_remaining(r)))
                .unwrap_or_default(),
            percent: b.percent_used,
        });
    }
    if let Some(b) = &data.weekly {
        cards.push(Card {
            label: "Weekly".into(),
            subtitle: b
                .resets_at
                .map(|r| format!("Resets {}", format_reset_date(r)))
                .unwrap_or_default(),
            percent: b.percent_used,
        });
    }
    cards
}

fn build_kimi_cards(data: &KimiUsage) -> Vec<Card> {
    let mut cards = Vec::new();
    if let Some(b) = &data.five_hour {
        cards.push(Card {
            label: data
                .five_hour_label
                .clone()
                .unwrap_or_else(|| "5h Limit".into()),
            subtitle: b
                .resets_at
                .map(|r| format!("Resets in {}", format_time_remaining(r)))
                .unwrap_or_default(),
            percent: b.percent_used,
        });
    }
    if let Some(b) = &data.weekly {
        cards.push(Card {
            label: "Weekly Limit".into(),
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
    // Cap the lower bound by the upper bound: on very narrow cards `inner.width / 2`
    // can fall below 8, and `clamp(8, <8)` panics (min > max). When that happens the
    // width cap wins and the gauge just takes half the inner width.
    let max_w = inner.width / 2;
    let gauge_w = (inner.height * 2).clamp(8.min(max_w), max_w);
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
        card.label.clone(),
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
    kimi: Option<KimiUsage>,
    kimi_error: Option<PollError>,
    last_updated: Option<DateTime<Local>>,
    theme: Theme,
}

fn render_app(frame: &mut Frame, app: &App) {
    let theme = &app.theme;
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(frame.area());

    // " Codex · Plus" — the plan tail is dropped when the API doesn't name one.
    let plan_title = |name: &'static str, plan: Option<&str>| match plan {
        Some(plan) => Line::from(vec![
            Span::styled(
                format!(" {name} "),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("· {plan}"), Style::default().fg(theme.dim)),
        ]),
        None => Line::from(Span::styled(
            format!(" {name}"),
            Style::default().add_modifier(Modifier::BOLD),
        )),
    };
    let kimi_title = plan_title("Kimi Code", app.kimi.as_ref().and_then(|k| k.plan.as_deref()));
    let codex_title = plan_title("Codex", app.codex.as_ref().and_then(|c| c.plan.as_deref()));

    // Order is deliberate: Claude Code, then Kimi Code, then Codex.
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
            cards: app.kimi.as_ref().map(build_kimi_cards),
            error: app.kimi_error.clone(),
            title: kimi_title,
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
        Span::styled("refresh", Style::default().fg(theme.dim)),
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
clui — TUI for Claude Code, Codex, and Kimi Code usage limits

USAGE
  clui [OPTIONS]

OPTIONS
  -h, --help            Show this help
  -V, --version         Show version

KEYS
  q/Esc quit · r refresh
";

fn parse_cli() -> Result<(), String> {
    // Every recognized flag terminates (help/version exit, anything else errors),
    // so the scan diverges on the first arg — that's intentional, not a bug.
    #[allow(clippy::never_loop)]
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("clui {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument `{other}` (try --help)")),
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    if let Err(e) = parse_cli() {
        eprintln!("clui: {e}");
        std::process::exit(2);
    }

    // Seed the UI from the disk cache so a fresh launch paints immediately
    // and doesn't spend a request while the cached data is still fresh.
    let mut cache = DiskCache::load();
    let claude_cached = cache.provider("claude", claude_from_json);
    let codex_cached = cache.provider("codex", codex_from_json);
    let kimi_cached = cache.provider("kimi", kimi_from_json);
    let claude_delay = startup_delay(claude_cached.as_ref().map(|c| c.fetched_at));
    let codex_delay = startup_delay(codex_cached.as_ref().map(|c| c.fetched_at));
    let kimi_delay = startup_delay(kimi_cached.as_ref().map(|c| c.fetched_at));
    let cached_at = claude_cached
        .as_ref()
        .map(|c| c.fetched_at)
        .into_iter()
        .chain(codex_cached.as_ref().map(|c| c.fetched_at))
        .chain(kimi_cached.as_ref().map(|c| c.fetched_at))
        .max();
    let claude_seed = claude_cached.map(|c| c.data);
    let codex_seed = codex_cached.map(|c| c.data);
    let kimi_seed = kimi_cached.map(|c| c.data);

    let (tx_msg, rx_msg) = mpsc::channel::<Msg>();
    let (tx_cmd, rx_cmd) = mpsc::channel::<()>();
    thread::spawn(move || {
        let mut claude = Poller::new(claude_delay);
        let mut codex = Poller::new(codex_delay);
        let mut kimi = Poller::new(kimi_delay);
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
            if let Some(result) = kimi.poll(fetch_kimi) {
                if let Ok(data) = &result {
                    cache.store("kimi", kimi_to_json(data));
                }
                if tx_msg.send(Msg::Kimi(result)).is_err() {
                    return;
                }
            }
            let sleep = claude
                .next
                .min(codex.next)
                .min(kimi.next)
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(100));
            match rx_cmd.recv_timeout(sleep) {
                Ok(()) => {
                    claude.request_now();
                    codex.request_now();
                    kimi.request_now();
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
        kimi: kimi_seed,
        kimi_error: None,
        last_updated: cached_at.map(|t| t.with_timezone(&Local)),
        theme: light_theme(),
    };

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
                Msg::Kimi(Ok(data)) => {
                    app.kimi = Some(data);
                    app.kimi_error = None;
                    app.last_updated = Some(Local::now());
                }
                Msg::Kimi(Err(e)) => app.kimi_error = Some(e),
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
    fn gauge_color_escalates_with_usage() {
        let t = light_theme();
        assert_eq!(t.gauge_color(0.0), t.gauge_low);
        assert_eq!(t.gauge_color(69.9), t.gauge_low);
        assert_eq!(t.gauge_color(70.0), t.gauge_mid);
        assert_eq!(t.gauge_color(89.9), t.gauge_mid);
        assert_eq!(t.gauge_color(90.0), t.gauge_high);
        assert_eq!(t.gauge_color(100.0), t.gauge_high);
    }

    #[test]
    fn kimi_block_uses_used_over_limit() {
        let detail = serde_json::json!({
            "limit": "100",
            "used": "13",
            "remaining": "87",
            "resetTime": "2026-07-26T06:59:36.376311Z",
        });
        let b = kimi_block(&detail).unwrap();
        assert_eq!(b.percent_used, 13.0);
        assert_eq!(
            b.resets_at.unwrap().to_rfc3339(),
            "2026-07-26T06:59:36.376311+00:00"
        );
    }

    #[test]
    fn kimi_block_falls_back_to_limit_minus_remaining() {
        let detail = serde_json::json!({
            "limit": "100",
            "remaining": "100",
        });
        let b = kimi_block(&detail).unwrap();
        assert_eq!(b.percent_used, 0.0);
        assert!(b.resets_at.is_none());
    }

    #[test]
    fn kimi_block_rejects_missing_or_zero_limit() {
        assert!(kimi_block(&serde_json::json!({"used": "5"})).is_none());
        assert!(kimi_block(&serde_json::json!({"limit": "0", "used": "5"})).is_none());
    }

    #[test]
    fn kimi_level_title_cases() {
        assert_eq!(format_kimi_level("LEVEL_INTERMEDIATE"), "Intermediate");
        assert_eq!(format_kimi_level("LEVEL_BASIC"), "Basic");
    }

    #[test]
    fn kimi_window_label_picks_hours_for_whole_hours() {
        assert_eq!(kimi_window_label(300), "5h Limit");
        assert_eq!(kimi_window_label(45), "45m Limit");
    }

    #[test]
    fn claude_scoped_weekly_reads_model_and_percent() {
        let json = serde_json::json!({
            "limits": [
                { "kind": "session", "percent": 20 },
                { "kind": "weekly_all", "percent": 14 },
                {
                    "kind": "weekly_scoped",
                    "percent": 22,
                    "resets_at": "2026-07-27T09:00:00.337141+00:00",
                    "scope": { "model": { "id": null, "display_name": "Fable" } },
                },
            ],
        });
        let (model, block) = parse_claude_scoped_weekly(&json).unwrap();
        assert_eq!(model, "Fable");
        assert_eq!(block.percent_used, 22.0);
        assert_eq!(
            block.resets_at.unwrap().to_rfc3339(),
            "2026-07-27T09:00:00.337141+00:00"
        );
    }

    #[test]
    fn claude_scoped_weekly_absent_when_no_scoped_entry() {
        let json = serde_json::json!({
            "limits": [{ "kind": "weekly_all", "percent": 14 }],
        });
        assert!(parse_claude_scoped_weekly(&json).is_none());
    }

    #[test]
    fn claude_scoped_weekly_falls_back_when_model_unnamed() {
        let json = serde_json::json!({
            "limits": [{ "kind": "weekly_scoped", "percent": 5 }],
        });
        let (model, block) = parse_claude_scoped_weekly(&json).unwrap();
        assert_eq!(model, "Scoped");
        assert_eq!(block.percent_used, 5.0);
    }
}
