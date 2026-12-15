//! Playback: one ffmpeg process decodes audio into the shared queue, another decodes
//! video into raw RGB frames. Video is slaved to the audio clock.
//!
//! Looping is seamless: near the end of a lap each decoder starts the ffmpeg for the
//! next one, and reads on from it the moment the first one ends, so the queue never
//! runs dry. Frames and the clock carry a lap number to keep the two laps apart.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::audio::{AudioOut, AudioShared};
use crate::youtube::{Stream, StreamInfo};

/// Fresh YouTube stream URLs answer 403 for the first few seconds, so failed decoders are
/// restarted a few times before giving up.
const MAX_ATTEMPTS: u32 = 10;
const RETRY_DELAY: Duration = Duration::from_millis(1500);
/// While looping, how long before the end of a lap the next lap's decoder starts.
const PREFETCH_SECS: f64 = 15.0;

/// Let ffmpeg decode video on the GPU when it can (`-hwaccel auto`: NVDEC, VAAPI,
/// VideoToolbox, ...; ffmpeg falls back to the CPU by itself). Set once at startup.
pub static HW_DECODE: AtomicBool = AtomicBool::new(false);

fn is_transient(err: &str) -> bool {
    err.contains("403")
}

pub struct Frame {
    /// Which pass through the video this frame is from (0 until it loops).
    pub lap: u32,
    pub pts: f64,
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

/// One ffmpeg process being read: its output and what it last said on stderr.
struct Proc {
    id: u32,
    out: ChildStdout,
    stderr: thread::JoinHandle<Option<String>>,
}

impl Proc {
    /// Reap the process and return its last stderr line.
    fn end(self, procs: &Procs) -> Option<String> {
        procs.end(self.id);
        self.stderr.join().ok().flatten()
    }
}

/// The ffmpeg processes of one decoder (the current lap's and, near the end of a
/// looping lap, the next one's), shared with its reader thread.
#[derive(Clone, Default)]
struct Procs {
    list: Arc<Mutex<Vec<Child>>>,
    stop: Arc<AtomicBool>,
}

impl Procs {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Child>> {
        self.list.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start `cmd`, unless the decoder was stopped meanwhile (checked under the lock,
    /// so a process can't slip in after `stop_all`).
    fn start(&self, mut cmd: Command) -> Result<Proc> {
        let mut list = self.lock();
        if self.stopped() {
            bail!("decoder stopped");
        }
        let mut child = cmd
            .spawn()
            .context("could not start ffmpeg (is it installed?)")?;
        let Some(out) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            bail!("ffmpeg stdout");
        };
        let stderr = last_stderr_line(&mut child);
        let id = child.id();
        list.push(child);
        Ok(Proc { id, out, stderr })
    }

    fn end(&self, id: u32) {
        let mut list = self.lock();
        if let Some(i) = list.iter().position(|c| c.id() == id) {
            let mut c = list.swap_remove(i);
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Relaxed)
    }

    fn stop_all(&self) {
        let mut list = self.lock();
        self.stop.store(true, Relaxed);
        for mut c in list.drain(..) {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Running ffmpeg processes plus their reader thread. Dropping it stops them all.
struct Job(Procs);

impl Drop for Job {
    fn drop(&mut self) {
        self.0.stop_all();
    }
}

/// Whether to loop, shared by the player and both decoder threads.
#[derive(Clone)]
struct Looping {
    on: Arc<AtomicBool>,
    duration: Option<f64>,
}

impl Looping {
    fn on(&self) -> bool {
        self.on.load(Relaxed)
    }

    /// Time to start the next lap's decoder: looping, and `pos` is close to the end.
    fn prefetch(&self, pos: f64) -> bool {
        self.on() && self.duration.is_some_and(|d| pos >= d - PREFETCH_SECS)
    }
}

/// Fill `buf` from `r` as far as it goes; less than its length only at the end.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    n
}

/// Which lap the clock is in, and the frame (counted since the reset) it started at.
/// `starts` holds where each lap after the first begins, in order.
fn lap_at(starts: &[u64], heard: u64) -> (u32, Option<u64>) {
    let n = starts.partition_point(|&s| s <= heard);
    (n as u32, n.checked_sub(1).map(|i| starts[i]))
}

struct VideoJob {
    _job: Job,
    rx: Receiver<Frame>,
    /// Set when ffmpeg exits before producing a single frame.
    error: Arc<Mutex<Option<String>>>,
}

pub struct Player {
    /// The video's page, which yt-dlp resolved the streams from.
    pub page: String,
    pub title: String,
    /// The uploader's name and channel page, when the video's page names them.
    pub channel: String,
    pub channel_url: Option<String>,
    pub duration: Option<f64>,
    pub aspect: f64,
    video_src: Stream,
    audio_src: Stream,
    shared: Arc<AudioShared>,
    rate: u32,
    channels: u16,
    fps: u32,
    size: (usize, usize),
    /// Stream position where the current decoders started.
    base: f64,
    audio_job: Option<Job>,
    video_job: Option<VideoJob>,
    pending: Option<Frame>,
    pub current: Option<Frame>,
    attempts: u32,
    retry_at: Option<Instant>,
    looping: Looping,
}

impl Player {
    /// Start playing `info` at `start` seconds in.
    pub fn new(
        info: StreamInfo,
        audio: &AudioOut,
        size: (usize, usize),
        fps: u32,
        start: f64,
    ) -> Result<Self> {
        let mut p = Player {
            page: info.page,
            title: info.title,
            channel: info.channel,
            channel_url: info.channel_url,
            duration: info.duration,
            aspect: info.aspect,
            video_src: info.video,
            audio_src: info.audio,
            shared: audio.shared.clone(),
            rate: audio.rate,
            channels: audio.channels,
            fps,
            size,
            base: 0.0,
            audio_job: None,
            video_job: None,
            pending: None,
            current: None,
            attempts: 0,
            retry_at: None,
            looping: Looping {
                on: Arc::new(AtomicBool::new(false)),
                duration: info.duration,
            },
        };
        p.shared.set_paused(false);
        p.restart(start)?;
        Ok(p)
    }

    fn restart(&mut self, pos: f64) -> Result<()> {
        // Stop old decoders before clearing, so they can't push stale samples afterwards.
        self.audio_job = None;
        self.video_job = None;
        self.shared.reset();
        self.base = pos;
        self.pending = None;
        self.audio_job = Some(spawn_audio(
            &self.audio_src,
            pos,
            self.rate,
            self.channels,
            self.shared.clone(),
            self.looping.clone(),
        )?);
        self.video_job = Some(spawn_video(
            &self.video_src,
            pos,
            0,
            self.size,
            self.fps,
            self.looping.clone(),
        )?);
        Ok(())
    }

    /// Current playback position in seconds, driven by what has been heard: what the
    /// sound card has played, minus the output delay.
    pub fn position(&self) -> f64 {
        self.clock().1
    }

    /// The lap being heard and the position in it.
    fn clock(&self) -> (u32, f64) {
        let heard = self.shared.heard_frames();
        let (lap, start) = lap_at(&self.shared.queue().lap_starts, heard);
        let secs = |frames: u64| frames as f64 / self.rate as f64;
        match start {
            Some(s) => (lap, secs(heard - s)),
            None => (lap, self.base + secs(heard)),
        }
    }

    pub fn looping(&self) -> bool {
        self.looping.on()
    }

    /// Play the video again from the top when it ends, without a gap.
    pub fn set_looping(&self, on: bool) {
        self.looping.on.store(on, Relaxed);
    }

    pub fn size(&self) -> (usize, usize) {
        self.size
    }

    pub fn paused(&self) -> bool {
        self.shared.paused()
    }

    pub fn toggle_pause(&self) {
        self.shared.set_paused(!self.paused());
    }

    pub fn seek(&mut self, delta: f64) -> Result<()> {
        let mut target = (self.position() + delta).max(0.0);
        if let Some(d) = self.duration {
            target = target.min((d - 1.0).max(0.0));
        }
        self.restart(target)
    }

    /// Restart only the video decoder at a new output size (terminal resized).
    pub fn resize(&mut self, size: (usize, usize)) -> Result<()> {
        self.size = size;
        self.video_job = None;
        self.pending = None;
        let (lap, pos) = self.clock();
        self.video_job = Some(spawn_video(
            &self.video_src,
            pos,
            lap,
            size,
            self.fps,
            self.looping.clone(),
        )?);
        Ok(())
    }

    /// Advance `current` to the newest frame that is due according to the audio clock.
    pub fn update(&mut self) {
        let Some(vj) = &self.video_job else { return };
        let (lap, pos) = self.clock();
        let due = pos + 0.5 / self.fps as f64;
        loop {
            if self.pending.is_none() {
                match vj.rx.try_recv() {
                    Ok(f) => self.pending = Some(f),
                    Err(_) => break,
                }
            }
            // Frames left over from an earlier lap are all due.
            if self
                .pending
                .as_ref()
                .is_some_and(|f| f.lap < lap || (f.lap == lap && f.pts <= due))
            {
                self.current = self.pending.take();
            } else {
                break;
            }
        }
    }

    /// `Some(Ok)` when playback reached the end, `Some(Err)` if the stream never opened.
    pub fn finished(&self) -> Option<Result<(), String>> {
        let q = self.shared.queue();
        if !(q.done && q.samples.is_empty()) {
            return None;
        }
        if q.received == 0
            && self.attempts < MAX_ATTEMPTS
            && q.error.as_deref().is_some_and(is_transient)
        {
            return None; // retry_transient() will restart it
        }
        if q.received == 0 {
            let why = q.error.as_deref().unwrap_or("ffmpeg returned no data");
            return Some(Err(format!("could not open the audio stream: {why}")));
        }
        Some(Ok(()))
    }

    /// Restart decoders that failed with a transient error, after a short delay.
    pub fn retry_transient(&mut self) -> Result<()> {
        let audio_failed = {
            let q = self.shared.queue();
            q.done && q.received == 0 && q.error.as_deref().is_some_and(is_transient)
        };
        let video_failed = self.video_error().is_some_and(|e| is_transient(&e));
        if !(audio_failed || video_failed) || self.attempts >= MAX_ATTEMPTS {
            self.retry_at = None;
            return Ok(());
        }
        match self.retry_at {
            None => self.retry_at = Some(Instant::now() + RETRY_DELAY),
            Some(at) if Instant::now() >= at => {
                self.retry_at = None;
                self.attempts += 1;
                if audio_failed {
                    self.restart(self.base)?;
                } else {
                    self.resize(self.size)?;
                }
            }
            Some(_) => {}
        }
        Ok(())
    }

    /// Waiting to restart a decoder that hit a transient error.
    pub fn retrying(&self) -> bool {
        self.retry_at.is_some()
    }

    /// Why the video decoder produced nothing, if it failed.
    pub fn video_error(&self) -> Option<String> {
        let vj = self.video_job.as_ref()?;
        vj.error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.audio_job = None;
        self.video_job = None;
        self.shared.reset();
    }
}

fn ffmpeg(src: &Stream, start: f64, video: bool) -> Command {
    let mut cmd = Command::new("ffmpeg");
    // -nostdin is essential: otherwise ffmpeg reads our keypresses from the terminal.
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    // Playlists (HLS/DASH) may point ffmpeg at further URLs; keep those to plain web protocols.
    cmd.args(["-protocol_whitelist", "http,https,tls,tcp,crypto"]);
    cmd.args([
        "-reconnect",
        "1",
        "-reconnect_streamed",
        "1",
        "-reconnect_delay_max",
        "4",
    ]);
    if !src.headers.is_empty() {
        let headers: String = src
            .headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}\r\n"))
            .collect();
        cmd.arg("-headers").arg(headers);
    }
    if start > 0.0 {
        cmd.arg("-ss").arg(format!("{start:.3}"));
    }
    if video && HW_DECODE.load(Relaxed) {
        cmd.args(["-hwaccel", "auto"]);
    }
    cmd.arg("-i").arg(&src.url);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Drain ffmpeg's stderr on a thread; the handle yields its last non-empty line.
fn last_stderr_line(child: &mut Child) -> thread::JoinHandle<Option<String>> {
    let stderr = child.stderr.take();
    thread::spawn(move || {
        let mut last = None;
        for line in BufReader::new(stderr?).lines().map_while(|l| l.ok()) {
            let line: String = line.chars().filter(|c| !c.is_control()).collect();
            if !line.trim().is_empty() {
                last = Some(line.trim().to_string());
            }
        }
        last
    })
}

fn audio_cmd(src: &Stream, start: f64, rate: u32, channels: u16) -> Command {
    let mut cmd = ffmpeg(src, start, false);
    cmd.args([
        "-vn",
        "-sn",
        "-ac",
        &channels.to_string(),
        "-ar",
        &rate.to_string(),
        "-f",
        "f32le",
        "-",
    ]);
    cmd
}

fn spawn_audio(
    src: &Stream,
    start: f64,
    rate: u32,
    channels: u16,
    shared: Arc<AudioShared>,
    looping: Looping,
) -> Result<Job> {
    let procs = Procs::default();
    let first = procs.start(audio_cmd(src, start, rate, channels))?;
    let src = src.clone();
    let p = procs.clone();
    // Stay about one second ahead of the device.
    let max_queued = rate as usize * channels as usize;
    let frame_bytes = 4 * channels as usize;

    thread::spawn(move || {
        let mut bytes = vec![0u8; 16 * 1024];
        let mut samples = Vec::with_capacity(bytes.len() / 4);
        let mut cur = first;
        // Where this lap started, how many frames of it were read, and whether its
        // first samples are still to be queued.
        let (mut lap_start, mut frames, mut new_lap) = (start, 0u64, false);
        let mut next: Option<Proc> = None;
        loop {
            loop {
                let n = read_full(&mut cur.out, &mut bytes);
                // A partial frame can only be the very end; drop it.
                let whole = n - n % frame_bytes;
                if whole > 0 {
                    samples.clear();
                    samples.extend(
                        bytes[..whole]
                            .chunks_exact(4)
                            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
                    );
                    loop {
                        {
                            let mut q = shared.queue();
                            if p.stopped() {
                                return;
                            }
                            if q.samples.len() < max_queued {
                                if new_lap {
                                    let at = q.received / u64::from(channels);
                                    q.lap_starts.push(at);
                                    new_lap = false;
                                }
                                q.samples.extend(&samples);
                                q.received += samples.len() as u64;
                                break;
                            }
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    frames += (whole / frame_bytes) as u64;
                    let pos = lap_start + frames as f64 / rate as f64;
                    if next.is_none() && looping.prefetch(pos) {
                        next = p.start(audio_cmd(&src, 0.0, rate, channels)).ok();
                    }
                }
                if n < bytes.len() {
                    break;
                }
            }
            let error = cur.end(&p);
            if p.stopped() {
                return;
            }
            // Go round again, unless this lap played nothing (it would never end).
            if looping.on() && frames > 0 {
                let following = next
                    .take()
                    .or_else(|| p.start(audio_cmd(&src, 0.0, rate, channels)).ok());
                if let Some(following) = following {
                    cur = following;
                    (lap_start, frames, new_lap) = (0.0, 0, true);
                    continue;
                }
            }
            if let Some(n) = next.take() {
                n.end(&p);
            }
            let mut q = shared.queue();
            if !p.stopped() {
                q.done = true;
                q.error = error;
            }
            return;
        }
    });

    Ok(Job(procs))
}

fn video_cmd(src: &Stream, start: f64, (w, h): (usize, usize), fps: u32) -> Command {
    let mut cmd = ffmpeg(src, start, true);
    let filter = format!(
        "fps={fps},scale={w}:{h}:force_original_aspect_ratio=decrease:flags=bilinear,\
         pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black,format=rgb24"
    );
    cmd.args(["-an", "-sn", "-vf", &filter, "-f", "rawvideo", "-"]);
    cmd
}

/// Decode video from `start` seconds into lap `lap` (see `Frame::lap`).
fn spawn_video(
    src: &Stream,
    start: f64,
    lap: u32,
    (w, h): (usize, usize),
    fps: u32,
    looping: Looping,
) -> Result<VideoJob> {
    let procs = Procs::default();
    let first = procs.start(video_cmd(src, start, (w, h), fps))?;
    let src = src.clone();
    let p = procs.clone();
    let error = Arc::new(Mutex::new(None));
    let error_slot = error.clone();

    // Small bound: the decoder blocks when it gets ahead, which keeps memory flat.
    let (tx, rx) = sync_channel::<Frame>(8);
    thread::spawn(move || {
        let (mut cur, mut lap, mut lap_start) = (first, lap, start);
        let mut next: Option<Proc> = None;
        let mut sent_any = false;
        loop {
            let mut i = 0u64;
            loop {
                let mut data = vec![0u8; w * h * 3];
                if read_full(&mut cur.out, &mut data) < data.len() {
                    break;
                }
                let pts = lap_start + i as f64 / fps as f64;
                if tx
                    .send(Frame {
                        lap,
                        pts,
                        w,
                        h,
                        data,
                    })
                    .is_err()
                {
                    return;
                }
                i += 1;
                sent_any = true;
                if next.is_none() && looping.prefetch(pts) {
                    next = p.start(video_cmd(&src, 0.0, (w, h), fps)).ok();
                }
            }
            let why = cur.end(&p);
            if p.stopped() {
                return;
            }
            if looping.on() && i > 0 {
                let following = next
                    .take()
                    .or_else(|| p.start(video_cmd(&src, 0.0, (w, h), fps)).ok());
                if let Some(following) = following {
                    (cur, lap, lap_start) = (following, lap + 1, 0.0);
                    continue;
                }
            }
            if let Some(n) = next.take() {
                n.end(&p);
            }
            if !sent_any {
                *error_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(why.unwrap_or_else(|| "ffmpeg returned no frames".into()));
            }
            return;
        }
    });

    Ok(VideoJob {
        _job: Job(procs),
        rx,
        error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lap_follows_the_heard_frames() {
        assert_eq!(lap_at(&[], 500), (0, None));
        let starts = [1_000, 3_000];
        assert_eq!(lap_at(&starts, 999), (0, None));
        assert_eq!(lap_at(&starts, 1_000), (1, Some(1_000)));
        assert_eq!(lap_at(&starts, 2_999), (1, Some(1_000)));
        assert_eq!(lap_at(&starts, 3_000), (2, Some(3_000)));
    }

    #[test]
    fn read_full_keeps_a_short_tail() {
        // Reads that come in pieces still fill the buffer; only the end is short.
        let mut r = std::io::Cursor::new(vec![7u8; 10]).chain(std::io::Cursor::new(vec![9u8; 3]));
        let mut buf = [0u8; 8];
        assert_eq!(read_full(&mut r, &mut buf), 8);
        assert_eq!(read_full(&mut r, &mut buf), 5);
        assert_eq!(&buf[..5], &[7, 7, 9, 9, 9]);
        assert_eq!(read_full(&mut r, &mut buf), 0);
    }

    /// Loops a 1 s tone served over local HTTP and checks the queue runs straight from
    /// the last sample of one lap into the first of the next. Needs ffmpeg and python3.
    #[test]
    #[ignore]
    fn audio_loops_without_a_gap() {
        let dir = std::env::temp_dir().join(format!("ytfx-loop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("tone.wav");
        let ok = Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .arg("aevalsrc=t:s=48000:d=1")
            .args(["-c:a", "pcm_f32le"])
            .arg(&wav)
            .status()
            .unwrap();
        assert!(ok.success());
        let port = 18_000 + std::process::id() % 1_000;
        let mut server = Command::new("python3")
            .args([
                "-m",
                "http.server",
                &port.to_string(),
                "--bind",
                "127.0.0.1",
            ])
            .current_dir(&dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let up = Instant::now() + Duration::from_secs(10);
        while std::net::TcpStream::connect(("127.0.0.1", port as u16)).is_err() {
            assert!(Instant::now() < up, "test server did not start");
            thread::sleep(Duration::from_millis(50));
        }

        let src = Stream {
            url: format!("http://127.0.0.1:{port}/tone.wav"),
            headers: vec![],
        };
        let shared = Arc::new(AudioShared::new());
        let looping = Looping {
            on: Arc::new(AtomicBool::new(true)),
            duration: Some(1.0),
        };
        let job = spawn_audio(&src, 0.0, 48_000, 1, shared.clone(), looping.clone()).unwrap();
        // Play it like the device would, as fast as it comes, for three laps.
        let mut heard = Vec::new();
        let until = Instant::now() + Duration::from_secs(10);
        while heard.len() < 3 * 48_000 + 100 && Instant::now() < until {
            heard.extend(shared.queue().samples.drain(..));
            thread::sleep(Duration::from_millis(2));
        }
        let starts = shared.queue().lap_starts.clone();
        drop(job);
        let _ = server.kill();
        let _ = server.wait();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(&starts[..2], &[48_000, 96_000], "every lap is exactly 1 s");
        // The tone is t itself: each lap ramps 0..1 and the next one starts at 0 again.
        for &s in &starts[..2] {
            let s = s as usize;
            assert!((heard[s - 1] - (47_999.0 / 48_000.0)).abs() < 1e-4);
            assert!(heard[s].abs() < 1e-6);
        }
    }
}
