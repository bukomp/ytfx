//! Like and dislike counts for the grid cards, from the Return YouTube Dislike API
//! (YouTube itself stopped publishing dislikes). Likes are YouTube's own; dislikes are
//! the API's estimate. Only the video id goes there: no cookies, no account.

use std::io::Read;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::preview::Cache;
use crate::youtube::is_video_id;

const API: &str = "https://returnyoutubedislikeapi.com/votes?videoId=";
/// Larger replies are refused (a real one is about 200 bytes).
const MAX_REPLY: u64 = 64 * 1024;
/// Counts kept in memory (a few bytes each).
const CACHE: usize = 2000;
const MAX_JOBS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Votes {
    pub likes: u64,
    pub dislikes: u64,
}

impl Votes {
    /// Share of likes among all votes, 0..=1; None without votes.
    pub fn ratio(self) -> Option<f64> {
        let total = self.likes.saturating_add(self.dislikes);
        (total > 0).then(|| self.likes as f64 / total as f64)
    }
}

pub fn cache() -> Cache<Votes> {
    Cache::new(CACHE, MAX_JOBS)
}

#[derive(Deserialize)]
struct Reply {
    likes: Option<f64>,
    dislikes: Option<f64>,
}

/// Look up the votes for one video (blocking; run it on a worker thread).
pub fn fetch(id: &str) -> Result<Votes> {
    if !is_video_id(id) {
        bail!("not a video id");
    }
    // -q first: ignore ~/.curlrc, so no cookie jar or proxy from it applies here.
    let mut child = Command::new("curl")
        .args([
            "-q",
            "--silent",
            "--fail",
            "--proto",
            "=https",
            "--max-time",
            "8",
        ])
        .args(["--max-filesize", &MAX_REPLY.to_string(), "--"])
        .arg(format!("{API}{id}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("could not run curl")?;
    // Read at most MAX_REPLY + 1 bytes, whatever curl's own limit does.
    let mut body = Vec::new();
    let read = child
        .stdout
        .take()
        .map(|out| out.take(MAX_REPLY + 1).read_to_end(&mut body));
    if body.len() as u64 > MAX_REPLY {
        let _ = child.kill();
        let _ = child.wait();
        bail!("vote reply too large");
    }
    let ok = child.wait().is_ok_and(|s| s.success());
    if !ok || !matches!(read, Some(Ok(_))) {
        bail!("vote lookup failed");
    }
    parse(&body)
}

fn parse(body: &[u8]) -> Result<Votes> {
    let r: Reply = serde_json::from_slice(body).context("bad vote reply")?;
    let count = |v: Option<f64>| v.filter(|v| v.is_finite() && *v >= 0.0).map(|v| v as u64);
    match (count(r.likes), count(r.dislikes)) {
        (Some(likes), Some(dislikes)) => Ok(Votes { likes, dislikes }),
        _ => bail!("no vote counts"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_counts_and_ratio() {
        let body = br#"{"id":"dQw4w9WgXcQ","likes":900,"dislikes":100,"rating":4.6,"viewCount":5}"#;
        let v = parse(body).unwrap();
        assert_eq!(
            v,
            Votes {
                likes: 900,
                dislikes: 100
            }
        );
        assert_eq!(v.ratio(), Some(0.9));
        assert_eq!(
            Votes {
                likes: 0,
                dislikes: 0
            }
            .ratio(),
            None
        );
        assert!(parse(br#"{"likes":-1,"dislikes":3}"#).is_err());
        assert!(parse(b"<html>").is_err());
        let huge = parse(br#"{"likes":1e300,"dislikes":1e300}"#).unwrap();
        // Absurd counts cap instead of overflowing.
        assert!(huge.ratio().is_some_and(|r| (0.0..=1.0).contains(&r)));
    }

    #[test]
    fn refuses_odd_ids() {
        assert!(fetch("../../etc").is_err());
        assert!(fetch("abc&x=1").is_err());
    }
}
