//! Thumbnails for the browser's grid and preview pane. ffmpeg fetches and decodes each image on a
//! background thread into raw RGB at a fixed size; a small cache keeps recent ones.

use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

/// Decode sizes: 16:9 for video and playlist thumbnails, square for channel avatars.
pub const WIDE: (usize, usize) = (320, 180);
pub const SQUARE: (usize, usize) = (176, 176);
/// Images kept in memory (about 170 KB each): a few screens of grid cards.
const CACHE: usize = 160;
/// Fetches running at once.
const MAX_JOBS: usize = 6;
/// How long what's on screen must stay put before anything is fetched for it, so
/// scrolling through a list doesn't start a download per row.
const SETTLE: Duration = Duration::from_millis(120);

pub struct Thumb {
    /// Unique per decoded image, so the graphics renderer can skip re-sending it.
    pub id: u64,
    pub data: Vec<u8>,
    pub w: usize,
    pub h: usize,
}

impl Thumb {
    pub fn new(data: Vec<u8>, (w, h): (usize, usize)) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Thumb {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            data,
            w,
            h,
        }
    }
}

pub enum Slot<T> {
    Loading,
    Ready(T),
    Failed,
}

pub type Thumbs = Cache<Thumb>;

/// Results of background fetches keyed by a string (a URL, a video id), with a cap on
/// the jobs running at once and on the results kept.
pub struct Cache<T> {
    slots: HashMap<String, Slot<T>>,
    /// Finished slots, oldest first, for eviction.
    order: VecDeque<String>,
    jobs: usize,
    max_jobs: usize,
    cap: usize,
    /// What the screen wants (a hash of the keys) and since when.
    want: Option<(u64, Instant)>,
}

impl Default for Cache<Thumb> {
    fn default() -> Self {
        Cache::new(CACHE, MAX_JOBS)
    }
}

impl<T> Cache<T> {
    pub fn new(cap: usize, max_jobs: usize) -> Self {
        Cache {
            slots: HashMap::new(),
            order: VecDeque::new(),
            jobs: 0,
            max_jobs,
            cap,
            want: None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Slot<T>> {
        self.slots.get(key)
    }

    /// Called every frame with the keys on screen, most wanted first. Once they have
    /// stayed the same for a moment, returns the ones to fetch now (as many as there are
    /// free job slots); each is marked loading.
    pub fn poll<'a>(
        &mut self,
        keys: impl IntoIterator<Item = &'a str>,
        now: Instant,
    ) -> Vec<String> {
        let keys: Vec<&str> = keys.into_iter().collect();
        let mut h = DefaultHasher::new();
        keys.hash(&mut h);
        let hash = h.finish();
        let missing: Vec<&str> = keys
            .into_iter()
            .filter(|k| !self.slots.contains_key(*k))
            .collect();
        if missing.is_empty() {
            self.want = None;
            return Vec::new();
        }
        match self.want {
            Some((wanted, since)) if wanted == hash => {
                if now.duration_since(since) < SETTLE {
                    return Vec::new();
                }
            }
            _ => {
                self.want = Some((hash, now));
                return Vec::new();
            }
        }
        let mut start = Vec::new();
        for key in missing {
            if self.jobs >= self.max_jobs {
                break;
            }
            self.jobs += 1;
            self.slots.insert(key.to_string(), Slot::Loading);
            start.push(key.to_string());
        }
        start
    }

    pub fn done(&mut self, key: String, result: Result<T>) {
        self.jobs = self.jobs.saturating_sub(1);
        let slot = match result {
            Ok(value) => Slot::Ready(value),
            Err(_) => Slot::Failed,
        };
        self.slots.insert(key.clone(), slot);
        self.order.push_back(key);
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.slots.remove(&old);
            }
        }
    }
}

/// Download `url` (already checked by `youtube::image_url`) and decode it to RGB24 of
/// exactly `w` x `h`, letterboxed if its aspect differs.
pub fn fetch(url: &str, (w, h): (usize, usize)) -> Result<Vec<u8>> {
    let fit = format!(
        "scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2"
    );
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error"])
        .args(["-protocol_whitelist", "https,tls,tcp"])
        // Give up on a stalled download (microseconds).
        .args(["-rw_timeout", "8000000"])
        .arg("-i")
        .arg(url)
        .args(["-frames:v", "1", "-vf", &fit])
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("could not run ffmpeg")?;
    if !out.status.success() || out.stdout.len() != w * h * 3 {
        bail!("thumbnail decode failed");
    }
    Ok(out.stdout)
}

/// Box-filter an RGB24 image down (or nearest-neighbour up) to `ow` x `oh`.
pub fn resample(data: &[u8], w: usize, h: usize, ow: usize, oh: usize) -> Vec<u8> {
    let mut out = vec![0u8; ow * oh * 3];
    if w == 0 || h == 0 || data.len() < w * h * 3 {
        return out;
    }
    for oy in 0..oh {
        let y0 = oy * h / oh;
        let y1 = ((oy + 1) * h / oh).max(y0 + 1).min(h);
        for ox in 0..ow {
            let x0 = ox * w / ow;
            let x1 = ((ox + 1) * w / ow).max(x0 + 1).min(w);
            let mut sum = [0u32; 3];
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = (y * w + x) * 3;
                    for c in 0..3 {
                        sum[c] += data[i + c] as u32;
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            let o = (oy * ow + ox) * 3;
            for c in 0..3 {
                out[o + c] = (sum[c] / n) as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_waits_for_the_screen_to_settle() {
        let mut t: Cache<u8> = Cache::new(8, 2);
        let t0 = Instant::now();
        assert!(t.poll(["a"], t0).is_empty());
        // Scrolling on restarts the wait.
        assert!(t.poll(["b", "c", "d"], t0 + SETTLE).is_empty());
        // Settled: as many as there are job slots, in order.
        assert_eq!(t.poll(["b", "c", "d"], t0 + SETTLE * 2), ["b", "c"]);
        // Loading ones aren't fetched again; the rest wait for a free slot.
        assert!(t.poll(["b", "c", "d"], t0 + SETTLE * 4).is_empty());
        t.done("b".into(), Ok(7));
        assert!(matches!(t.get("b"), Some(Slot::Ready(7))));
        assert_eq!(t.poll(["b", "c", "d"], t0 + SETTLE * 5), ["d"]);
        t.done("c".into(), Err(anyhow::anyhow!("x")));
        t.done("d".into(), Ok(1));
        assert!(t.poll(["b", "c", "d"], t0 + SETTLE * 9).is_empty());
    }

    #[test]
    fn cache_evicts_oldest() {
        let mut t: Cache<u8> = Cache::new(4, 1);
        for i in 0..=4 {
            t.done(i.to_string(), Err(anyhow::anyhow!("x")));
        }
        assert!(t.get("0").is_none());
        assert!(t.get("4").is_some());
    }

    #[test]
    fn resample_averages() {
        // 2x1 black and white -> one grey pixel; 1x1 -> 2x2 copies.
        assert_eq!(
            resample(&[0, 0, 0, 255, 255, 255], 2, 1, 1, 1),
            [127, 127, 127]
        );
        assert_eq!(resample(&[9, 8, 7], 1, 1, 2, 2), [9, 8, 7].repeat(4));
    }
}
