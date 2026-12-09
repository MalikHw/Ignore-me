//! Game list ("detectable applications") loading.
//!
//! Every source below ultimately carries the same data: Discord's public
//! `GET /applications/detectable` endpoint, which lists every application
//! Discord can auto-detect, with the executable names it looks for.
//!
//! Sources, tried in this order:
//!   1. GitHub Pages mirror - refreshed daily by `.github/workflows/pages.yaml`
//!      from the `DETECTABLE_ENDPOINT` repo secret (not visible in the repo).
//!   2. Discord directly - `https://discord.com/api/applications/detectable`.
//!   3. Bundled snapshot - `assets/gamelist.json`, compiled into the binary.

use serde::Deserialize;
use std::time::Duration;

pub const MIRROR_URL: &str = "https://markterence.github.io/discord-quest-completer/detectable.json";
pub const DISCORD_URL: &str = "https://discord.com/api/applications/detectable";
static BUNDLED: &[u8] = include_bytes!("../assets/gamelist.json");

#[derive(Debug, Clone, Deserialize)]
pub struct GameExecutable {
    pub name: String,
    #[serde(default)]
    pub os: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Game {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub executables: Vec<GameExecutable>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    GithubMirror,
    Discord,
    Bundled,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::GithubMirror => "GitHub mirror",
            Source::Discord => "Discord",
            Source::Bundled => "bundled snapshot",
        }
    }
}

pub enum FetchEvent {
    /// Human readable progress line (also written to the log).
    Progress(String),
    Done { source: Source, games: Vec<Game> },
}

fn parse(bytes: &[u8]) -> Result<Vec<Game>, String> {
    let games: Vec<Game> = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    // Same sanity check the old frontend did: must be a non-empty array of real entries.
    match games.first() {
        Some(g) if !g.name.is_empty() && !g.id.is_empty() => Ok(games),
        _ => Err("list is empty or malformed".into()),
    }
}

fn http_get(url: &str) -> Result<Vec<u8>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("discord-quest-completer")
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client.get(url).send().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    resp.bytes().map(|b| b.to_vec()).map_err(|e| e.to_string())
}

/// Blocking; run on a worker thread. Always ends with `FetchEvent::Done`
/// because the bundled snapshot is the last resort.
pub fn fetch_all(emit: impl Fn(FetchEvent)) {
    for (source, url) in [
        (Source::GithubMirror, MIRROR_URL),
        (Source::Discord, DISCORD_URL),
    ] {
        emit(FetchEvent::Progress(format!("Fetching game list from {}...", source.label())));
        match http_get(url).and_then(|b| parse(&b)) {
            Ok(games) => {
                emit(FetchEvent::Done { source, games });
                return;
            }
            Err(e) => emit(FetchEvent::Progress(format!(
                "Error fetching from {}: {e}",
                source.label()
            ))),
        }
    }

    emit(FetchEvent::Progress("Using bundled game list as fallback...".into()));
    let games = parse(BUNDLED).unwrap_or_default();
    emit(FetchEvent::Done { source: Source::Bundled, games });
}
