//! Saving a video, or just its audio, to the downloads folder with `yt-dlp`.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result, bail};

use crate::youtube;

/// Marks yt-dlp's progress lines on stdout; the other line there is the saved file.
const PROGRESS: &str = "ytfx:";
/// Of a video download's progress bar, the share that is the picture; the audio comes
/// after it as a second, much smaller file.
const PICTURE_SHARE: f32 = 0.9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    Video,
    Audio,
}

impl What {
    pub fn noun(self) -> &'static str {
        match self {
            What::Video => "video",
            What::Audio => "audio",
        }
    }
}

/// A running download, shared between the thread that runs it and the app.
#[derive(Clone, Default)]
pub struct Job {
    percent: Arc<AtomicU32>,
    child: Arc<Mutex<Option<Child>>>,
    cancelled: Arc<AtomicBool>,
}

impl Job {
    /// How far it is, 0 to 100.
    pub fn percent(&self) -> u32 {
        self.percent.load(Relaxed)
    }

    /// Stop it. What was fetched so far stays as a `.part` file that a later download
    /// of the same video picks up.
    pub fn cancel(&self) {
        self.cancelled.store(true, Relaxed);
        if let Some(child) = self.lock().as_mut() {
            let _ = child.kill();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Child>> {
        self.child.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Where downloads go: `~/Downloads`.
pub fn dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .context("HOME is not set")?;
    Ok(PathBuf::from(home).join("Downloads"))
}

/// `path` with the home directory written as `~`, cleaned for the terminal.
pub fn show(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let text = match home.and_then(|h| path.strip_prefix(h).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    };
    youtube::clean(&text)
}

/// Download the video on the page `url` (or its audio) and return the saved file.
/// Blocks until it is done; `job` reports progress and can stop it.
pub fn run(url: &str, what: What, job: &Job) -> Result<PathBuf> {
    let dir = dir()?;
    fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;
    match run_as(url, what, &dir, job, true) {
        // Same fallback as `youtube::resolve`: signed out still works for public videos
        // when yt-dlp can't solve the signed-in player.
        Err(e) if youtube::signed_in() && youtube::is_no_formats(&e.to_string()) => {
            run_as(url, what, &dir, job, false).map_err(|_| youtube::outdated_hint(e))
        }
        Err(e) if youtube::is_no_formats(&e.to_string()) => Err(youtube::outdated_hint(e)),
        other => other,
    }
}

fn run_as(url: &str, what: What, dir: &Path, job: &Job, signed_in: bool) -> Result<PathBuf> {
    let (mut cmd, _cookies) = youtube::yt_dlp_as(url, signed_in)?;
    cmd.args(["--no-playlist", "--no-warnings", "--quiet", "--no-simulate"])
        .args(["--progress", "--newline", "--progress-template"])
        .arg(format!("download:{PROGRESS}%(progress._percent_str)s"))
        .args(["--print", "after_move:filepath", "--embed-metadata"]);
    match what {
        // The sharpest picture; at the same sharpness, H.264 and AAC, which play
        // everywhere (YouTube has them up to 1080p).
        What::Video => cmd
            .args(["-S", "res,vcodec:h264,acodec:aac"])
            .args(["--merge-output-format", "mp4/mkv"]),
        // The best audio there is, converted to mp3 at the best variable bitrate.
        What::Audio => cmd
            .args(["-f", "ba/b", "-x", "--audio-format", "mp3"])
            .args(["--audio-quality", "0"]),
    };
    cmd.arg("-P")
        .arg(dir)
        .args(["-o", "%(title).150B [%(id)s].%(ext)s", "--"])
        .arg(url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .context("could not run yt-dlp (is it installed and on PATH?)")?;
    let stdout = child.stdout.take().context("no yt-dlp output")?;
    let mut stderr = child.stderr.take().context("no yt-dlp output")?;
    *job.lock() = Some(child);
    if job.cancelled.load(Relaxed) {
        job.cancel();
    }
    // Read errors on the side, so a full pipe there can't stall yt-dlp.
    let errors = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    job.percent.store(0, Relaxed);
    let (mut file, mut pass, mut last) = (None, 0, 0.0);
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        match line.strip_prefix(PROGRESS) {
            Some(p) => {
                let Ok(p) = p.trim().trim_end_matches('%').parse::<f32>() else {
                    continue;
                };
                // The bar starting over is the next file (the audio after the picture).
                if p + 5.0 < last {
                    pass += 1;
                }
                last = p;
                job.percent.store(overall(what, pass, p), Relaxed);
            }
            None if !line.trim().is_empty() => file = Some(PathBuf::from(line)),
            None => {}
        }
    }
    let status = job.lock().take().map(|mut c| c.wait());
    let stderr = errors.join().unwrap_or_default();
    if job.cancelled.load(Relaxed) {
        bail!("download stopped");
    }
    if !matches!(status, Some(Ok(s)) if s.success()) {
        if let Some(msg) = youtube::cookie_read_error(&String::from_utf8_lossy(&stderr)) {
            bail!("{msg}");
        }
        bail!("yt-dlp: {}", youtube::last_line(&stderr));
    }
    Ok(file.unwrap_or_else(|| dir.to_path_buf()))
}

/// Percent of the whole download, from the percent `p` of its file number `pass`.
fn overall(what: What, pass: u32, p: f32) -> u32 {
    let p = p.clamp(0.0, 100.0);
    let all = match (what, pass) {
        (What::Audio, _) => p,
        (What::Video, 0) => p * PICTURE_SHARE,
        (What::Video, _) => 100.0 * PICTURE_SHARE + p * (1.0 - PICTURE_SHARE),
    };
    all as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_progress_covers_both_files() {
        assert_eq!(overall(What::Audio, 0, 42.6), 42);
        assert_eq!(overall(What::Video, 0, 50.0), 45);
        assert_eq!(overall(What::Video, 0, 100.0), 90);
        assert_eq!(overall(What::Video, 1, 50.0), 95);
        assert_eq!(overall(What::Video, 1, 250.0), 100);
    }

    /// Really downloads: `HOME=<empty dir> YTFX_URL=<video page> cargo test saves -- --ignored`.
    #[test]
    #[ignore]
    fn saves_video_and_audio() {
        let url = std::env::var("YTFX_URL").expect("set YTFX_URL");
        for (what, ext) in [(What::Audio, "mp3"), (What::Video, "mp4")] {
            let job = Job::default();
            let file = run(&url, what, &job).unwrap();
            assert!(file.starts_with(dir().unwrap()), "{file:?}");
            assert_eq!(file.extension().unwrap(), ext);
            assert!(fs::metadata(&file).unwrap().len() > 0);
            assert!(job.percent() > 0);
        }
    }

    #[test]
    fn a_cancelled_job_stops_its_process() {
        let job = Job::default();
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        *job.lock() = Some(child);
        job.cancel();
        let status = job.lock().take().unwrap().wait().unwrap();
        assert!(!status.success());
        assert!(job.cancelled.load(Relaxed));
    }
}
