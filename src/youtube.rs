//! YouTube access through the `yt-dlp` CLI (no API key needed).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

/// How yt-dlp authenticates. None when signed out.
#[derive(Clone, Debug)]
pub enum Auth {
    /// A Netscape cookies.txt; each run gets a private copy (see `CookieCopy`).
    CookiesFile(PathBuf),
    /// yt-dlp reads this browser's cookie store.
    Browser(String),
}

static AUTH: Mutex<Option<Auth>> = Mutex::new(None);
static COPIES: AtomicU64 = AtomicU64::new(0);

pub fn set_auth(auth: Option<Auth>) {
    *AUTH.lock().unwrap_or_else(|e| e.into_inner()) = auth;
    forget_browser_cookies();
    warm_browser_cookies();
}

pub fn signed_in() -> bool {
    AUTH.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

pub(crate) fn auth() -> Option<Auth> {
    AUTH.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Every cookie yt-dlp reads from `browser`, as Netscape cookies.txt text (all sites: the
/// caller keeps what it needs). yt-dlp saves its cookie jar into a private temporary
/// file, which is deleted before this returns.
pub(crate) fn browser_cookies(browser: &str) -> Result<String> {
    struct Gone(PathBuf);
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let n = COPIES.fetch_add(1, Relaxed);
    let path = std::env::temp_dir().join(format!("ytfx-cookies-{}-{n}.txt", std::process::id()));
    // Made here with mode 0600; yt-dlp writes into it and keeps the mode.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut f| f.write_all(b"# Netscape HTTP Cookie File\n"))
        .context("can't create a temporary cookie file")?;
    let jar = Gone(path);
    // With no URL yt-dlp stops with a usage error, after it has saved the cookie jar.
    let out = Command::new("yt-dlp")
        .stdin(Stdio::null())
        .arg("--cookies-from-browser")
        .arg(browser_spec(browser))
        .arg("--cookies")
        .arg(&jar.0)
        .output()
        .context("could not run yt-dlp")?;
    let text = String::from_utf8_lossy(&fs::read(&jar.0)?).into_owned();
    if !text.lines().any(|l| cookie_key(l).is_some()) {
        let stderr = String::from_utf8_lossy(&out.stderr);
        match cookie_read_error(&stderr) {
            Some(msg) => bail!("{msg}"),
            None => bail!("yt-dlp read no cookies from {browser}"),
        }
    }
    Ok(text)
}

/// Browser cookies younger than this are used as they are.
const BROWSER_COOKIES_FRESH: Duration = Duration::from_secs(300);
/// Older ones, up to this age, are still used while a fresh read runs in the background;
/// past it a request waits for the read.
const BROWSER_COOKIES_USABLE: Duration = Duration::from_secs(3600);

/// A browser's youtube.com cookies, read once and shared by every yt-dlp run and
/// YouTube API call. Reading the cookie store means decrypting every cookie the browser
/// has (seconds of CPU for a well-used profile), which made each request that slow.
struct BrowserJar {
    browser: String,
    read_at: Instant,
    /// Netscape cookies.txt text, only youtube.com cookies.
    text: String,
}

static BROWSER_JAR: Mutex<Option<BrowserJar>> = Mutex::new(None);
/// Held while yt-dlp reads the browser, so requests at once share one read.
static BROWSER_READ: Mutex<()> = Mutex::new(());
static BROWSER_REFRESHING: AtomicBool = AtomicBool::new(false);

/// The kept cookies of `browser` and their age.
fn kept_browser_cookies(browser: &str) -> Option<(String, Duration)> {
    let jar = BROWSER_JAR.lock().unwrap_or_else(|e| e.into_inner());
    jar.as_ref()
        .filter(|j| j.browser == browser)
        .map(|j| (j.text.clone(), j.read_at.elapsed()))
}

/// Read `browser`'s youtube.com cookies and keep them.
fn read_browser_cookies(browser: &str) -> Result<String> {
    let text = youtube_only(&browser_cookies(browser)?);
    *BROWSER_JAR.lock().unwrap_or_else(|e| e.into_inner()) = Some(BrowserJar {
        browser: browser.to_string(),
        read_at: Instant::now(),
        text: text.clone(),
    });
    Ok(text)
}

/// `browser`'s youtube.com cookies as cookies.txt text, read from the browser at most
/// once every few minutes.
pub(crate) fn youtube_browser_cookies(browser: &str) -> Result<String> {
    match kept_browser_cookies(browser) {
        Some((text, age)) if age < BROWSER_COOKIES_FRESH => return Ok(text),
        Some((text, age)) if age < BROWSER_COOKIES_USABLE => {
            refresh_browser_cookies(browser);
            return Ok(text);
        }
        _ => {}
    }
    let _reading = BROWSER_READ.lock().unwrap_or_else(|e| e.into_inner());
    // Another request may have read them while this one waited.
    match kept_browser_cookies(browser) {
        Some((text, age)) if age < BROWSER_COOKIES_FRESH => Ok(text),
        _ => read_browser_cookies(browser),
    }
}

/// Read the browser's cookies again in the background, unless that already runs.
fn refresh_browser_cookies(browser: &str) {
    if BROWSER_REFRESHING.swap(true, Relaxed) {
        return;
    }
    let browser = browser.to_string();
    std::thread::spawn(move || {
        {
            let _reading = BROWSER_READ.lock().unwrap_or_else(|e| e.into_inner());
            let fresh = kept_browser_cookies(&browser)
                .is_some_and(|(_, age)| age < BROWSER_COOKIES_FRESH);
            if !fresh {
                let _ = read_browser_cookies(&browser);
            }
        }
        BROWSER_REFRESHING.store(false, Relaxed);
    });
}

/// When signed in through a browser, read its cookies in the background now, so the
/// first request doesn't wait for that.
pub fn warm_browser_cookies() {
    if let Some(Auth::Browser(browser)) = auth() {
        std::thread::spawn(move || {
            let _ = youtube_browser_cookies(&browser);
        });
    }
}

/// Drop the kept browser cookies (YouTube refused them), so the next request reads the
/// browser again.
pub(crate) fn forget_browser_cookies() {
    *BROWSER_JAR.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The header and youtube.com cookie lines of a cookies.txt.
fn youtube_only(text: &str) -> String {
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    for line in text.lines() {
        if cookie_key(line).is_some_and(|k| is_youtube_domain(k.0)) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// yt-dlp saves its cookie jar back to the `--cookies` file when it exits (truncate and
/// rewrite, no locking), so it never gets the saved file: each run reads a private copy
/// that is deleted afterwards. Cookies YouTube refreshed during the run are merged back
/// into the saved account file (see `save_back`), which keeps that session alive.
pub(crate) struct CookieCopy {
    path: PathBuf,
    /// Where cookies refreshed during the run go back to, if anywhere.
    source: Option<SaveBack>,
    /// The copy's contents before yt-dlp ran.
    before: String,
}

enum SaveBack {
    /// The account file ytfx manages.
    File(PathBuf),
    /// The kept cookies of this browser.
    Browser(String),
}

/// Serializes merges into the saved cookie file between concurrent yt-dlp runs.
static SAVE_BACK: Mutex<()> = Mutex::new(());

impl CookieCopy {
    fn new(src: &Path) -> Result<Self> {
        let data = fs::read(src).with_context(|| format!("can't read {}", src.display()))?;
        // Only the account file ytfx manages gets updates; a --cookies file stays untouched.
        let ours = crate::account::cookies_path().is_ok_and(|p| p == src);
        Self::with(&data, ours.then(|| SaveBack::File(src.to_path_buf())))
    }

    /// A copy of the kept cookies of `browser`.
    fn of_browser(browser: &str) -> Result<Self> {
        let text = youtube_browser_cookies(browser)?;
        Self::with(text.as_bytes(), Some(SaveBack::Browser(browser.to_string())))
    }

    fn with(data: &[u8], source: Option<SaveBack>) -> Result<Self> {
        let n = COPIES.fetch_add(1, Relaxed);
        let path =
            std::env::temp_dir().join(format!("ytfx-cookies-{}-{n}.txt", std::process::id()));
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .context("can't create a temporary cookie file")?;
        let copy = CookieCopy {
            path,
            source,
            before: String::from_utf8_lossy(data).into_owned(),
        };
        f.write_all(data)?;
        Ok(copy)
    }

    /// Merge cookies that changed during the run into the saved file.
    fn save_back(&self) -> Result<()> {
        let Some(source) = &self.source else {
            return Ok(());
        };
        let after = String::from_utf8_lossy(&fs::read(&self.path)?).into_owned();
        match source {
            SaveBack::File(source) => {
                let _lock = SAVE_BACK.lock().unwrap_or_else(|e| e.into_inner());
                let current = fs::read_to_string(source)?;
                if let Some(merged) = merge_cookies(&current, &self.before, &after) {
                    crate::account::write_private(source, &merged)?;
                }
            }
            SaveBack::Browser(browser) => {
                let mut jar = BROWSER_JAR.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(jar) = jar.as_mut().filter(|j| j.browser == *browser)
                    && let Some(merged) = merge_cookies(&jar.text, &self.before, &after)
                {
                    jar.text = merged;
                }
            }
        }
        Ok(())
    }
}

impl Drop for CookieCopy {
    fn drop(&mut self) {
        let _ = self.save_back();
        let _ = fs::remove_file(&self.path);
    }
}

/// Delete temporary cookie copies: this process's own (call on exit, when background runs
/// may still hold some), and those of earlier ytfx processes that are gone.
pub fn remove_cookie_copies(own: bool) {
    let me = std::process::id();
    let Ok(dir) = fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("ytfx-cookies-"))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        // SAFETY: kill with signal 0 only checks whether the process exists.
        let alive = pid != me && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
        if (pid == me && own) || (pid != me && !alive) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// (domain, path, name) of a Netscape cookie line, or None for comments and junk.
fn cookie_key(line: &str) -> Option<(&str, &str, &str)> {
    let body = line.strip_prefix("#HttpOnly_").unwrap_or(line);
    if body.starts_with('#') || line.chars().any(|c| c.is_control() && c != '\t') {
        return None;
    }
    let f: Vec<&str> = body.split('\t').collect();
    (f.len() == 7).then(|| (f[0], f[2], f[5]))
}

fn is_youtube_domain(domain: &str) -> bool {
    let d = domain.trim_start_matches('.');
    d == "youtube.com" || d.ends_with(".youtube.com")
}

/// Apply what a yt-dlp run changed (`before` -> `after`) to `current`: youtube.com
/// cookies that are new or have a new value. Removals are ignored. None if nothing changed.
fn merge_cookies(current: &str, before: &str, after: &str) -> Option<String> {
    let old: std::collections::HashSet<&str> = before.lines().collect();
    let changed: Vec<(_, &str)> = after
        .lines()
        .filter(|l| !old.contains(l))
        .filter_map(|l| cookie_key(l).map(|k| (k, l)))
        .filter(|(k, _)| is_youtube_domain(k.0))
        .collect();
    if changed.is_empty() {
        return None;
    }
    let mut lines: Vec<&str> = current.lines().collect();
    let mut out_changed = false;
    for (key, line) in changed {
        match lines.iter().position(|l| cookie_key(l) == Some(key)) {
            Some(i) if lines[i] != line => {
                lines[i] = line;
                out_changed = true;
            }
            Some(_) => {}
            None => {
                lines.push(line);
                out_changed = true;
            }
        }
    }
    out_changed.then(|| lines.join("\n") + "\n")
}

/// A yt-dlp command for `target`, signed in only when the target is YouTube itself, so
/// account cookies never go to other sites. Keep the CookieCopy alive while it runs.
fn yt_dlp(target: &str) -> Result<(Command, Option<CookieCopy>)> {
    yt_dlp_as(target, true)
}

/// Like `yt_dlp`; `signed_in: false` leaves the account out even for YouTube.
pub(crate) fn yt_dlp_as(target: &str, signed_in: bool) -> Result<(Command, Option<CookieCopy>)> {
    let mut cmd = Command::new("yt-dlp");
    cmd.stdin(Stdio::null());
    let auth = if signed_in {
        AUTH.lock().unwrap_or_else(|e| e.into_inner()).clone()
    } else {
        None
    };
    let mut copy = None;
    if is_youtube_target(target) {
        match auth {
            Some(Auth::Browser(b)) => {
                let c = CookieCopy::of_browser(&b)?;
                cmd.arg("--cookies").arg(&c.path);
                copy = Some(c);
            }
            Some(Auth::CookiesFile(src)) => {
                let c = CookieCopy::new(&src)?;
                cmd.arg("--cookies").arg(&c.path);
                copy = Some(c);
            }
            None => {}
        }
    }
    Ok((cmd, copy))
}

/// yt-dlp's `--cookies-from-browser` value (`BROWSER[+KEYRING][:PROFILE]`) for `browser`.
/// On Linux, yt-dlp guesses the keyring from the desktop and picks the basic store on
/// Hyprland, Sway and other window managers. A Chromium browser started with
/// `--password-store=…` in its flags file (Omarchy sets gnome-libsecret) encrypts its
/// cookies with that keyring instead, and yt-dlp then decrypts none of them.
fn browser_spec(browser: &str) -> String {
    let (name, rest) = browser.split_at(browser.find(':').unwrap_or(browser.len()));
    if !cfg!(target_os = "linux") || name.contains('+') {
        return browser.into();
    }
    let flags = |file: &str| {
        crate::account::xdg_config_home()
            .ok()
            .and_then(|dir| fs::read_to_string(dir.join(file)).ok())
    };
    let files: &[&str] = match name {
        "chromium" => &["chromium-flags.conf"],
        "chrome" => &["chrome-flags.conf", "google-chrome-flags.conf"],
        "brave" => &["brave-flags.conf", "brave-browser-flags.conf"],
        "edge" => &["microsoft-edge-stable-flags.conf"],
        "vivaldi" => &["vivaldi-stable.conf"],
        _ => &[],
    };
    let store = files
        .iter()
        .filter_map(|f| flags(f))
        .find_map(|t| password_store(&t));
    let keyring = match store.as_deref() {
        Some("gnome-libsecret" | "gnome-keyring" | "gnome") => "gnomekeyring",
        Some("kwallet") => "kwallet",
        Some("kwallet5") => "kwallet5",
        Some("kwallet6") => "kwallet6",
        Some("basic") => "basictext",
        _ => return browser.into(),
    };
    format!("{name}+{keyring}{rest}")
}

/// The `--password-store=` value in a Chromium flags file.
fn password_store(flags: &str) -> Option<String> {
    flags
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .flat_map(str::split_whitespace)
        .find_map(|w| w.strip_prefix("--password-store="))
        .map(|v| v.trim_matches(['"', '\'']).to_string())
}

/// A clearer message when yt-dlp could not read the browser's cookies, which it otherwise
/// only reports as a missing sign-in.
pub(crate) fn cookie_read_error(stderr: &str) -> Option<&'static str> {
    if stderr.contains("secretstorage not available") {
        return Some(
            "yt-dlp needs the Python `secretstorage` module to read the browser's cookies from \
             the GNOME keyring: install python-secretstorage (Arch) or python3-secretstorage \
             (Debian/Ubuntu)",
        );
    }
    // secretstorage's LockedException: yt-dlp does not ask the keyring to unlock.
    if stderr.contains("Item is locked") || stderr.contains("Collection is locked") {
        return Some(
            "the GNOME keyring is locked, so yt-dlp cannot read the browser's cookie key. \
             Unlock it (open the browser, or unlock \"Login\" in Seahorse) and try again",
        );
    }
    // secretstorage's ItemNotFoundException: the keyring lists an item that it cannot
    // return. yt-dlp reads every item in the default collection, so one broken entry
    // stops it before it reaches the browser's key.
    if stderr.contains("Item does not exist") {
        return Some(
            "yt-dlp could not read the GNOME keyring: it lists an item that does not exist. \
             Restart the keyring (systemctl --user restart gnome-keyring-daemon, or log out and \
             in), or delete the broken entry in Seahorse",
        );
    }
    (stderr.contains("cannot decrypt") || stderr.contains("failed to decrypt")).then_some(
        "yt-dlp could not decrypt the browser's cookies (wrong keyring?). Name it with \
         --cookies-from-browser, e.g. chromium+gnomekeyring or chrome+kwallet6",
    )
}

/// A yt-dlp search or feed keyword, or an http(s) URL on a YouTube host.
pub fn is_youtube_target(target: &str) -> bool {
    if target.starts_with(":yt") || target.starts_with("ytsearch") {
        return true;
    }
    let Some(rest) = target
        .strip_prefix("https://")
        .or_else(|| target.strip_prefix("http://"))
    else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    matches!(
        host,
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be"
    )
}

/// Account feeds (need sign-in).
pub const HOME: &str = ":ytrec";
pub const SUBSCRIPTIONS: &str = ":ytsubs";

const SITE: &str = "https://www.youtube.com/";

/// Feeds and library pages that only exist for a signed-in account.
pub fn needs_account(target: &str) -> bool {
    target.starts_with(':') || target.starts_with("https://www.youtube.com/feed/")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Video,
    Playlist,
    Channel,
}

/// One row of a list: a video, or a playlist / channel that opens into another list.
#[derive(Debug, Clone)]
pub struct Entry {
    pub kind: Kind,
    /// Video id for videos; for lists a youtube.com URL or a yt-dlp feed keyword.
    pub target: String,
    pub title: String,
    pub channel: String,
    pub duration: Option<f64>,
    pub views: Option<u64>,
    /// Extra details for the preview pane.
    pub meta: Meta,
}

/// What the preview pane shows beyond the list row. Everything is optional: feeds and
/// search results fill in different parts.
#[derive(Debug, Clone, Default)]
pub struct Meta {
    /// A thumbnail (videos, playlists) or avatar (channels) on a YouTube image host.
    pub thumbnail: Option<String>,
    /// The snippet YouTube shows in search results.
    pub description: Option<String>,
    pub live: bool,
    /// Viewers right now, for live streams.
    pub watching: Option<u64>,
    pub followers: Option<u64>,
    /// The channel's @handle.
    pub handle: Option<String>,
    /// The uploader's channel page (videos and playlists), when the listing names it.
    pub channel_url: Option<String>,
}

impl Entry {
    pub fn url(&self) -> String {
        match self.kind {
            Kind::Video => format!("{SITE}watch?v={}", self.target),
            _ => self.target.clone(),
        }
    }

    /// The image the preview pane shows; videos without one in the listing use the
    /// standard thumbnail for their id.
    pub fn thumbnail_url(&self) -> Option<String> {
        self.meta.thumbnail.clone().or_else(|| {
            (self.kind == Kind::Video && is_video_id(&self.target))
                .then(|| format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", self.target))
        })
    }

    /// What to list when this entry is opened (channels open on their uploads).
    pub fn list_target(&self) -> String {
        let t = &self.target;
        let tabbed = ["/videos", "/streams", "/shorts", "/playlists"]
            .iter()
            .any(|tab| t.ends_with(tab));
        if self.kind == Kind::Channel && !tabbed {
            format!("{}/videos", t.trim_end_matches('/'))
        } else {
            list_url(t)
        }
    }

    fn folder(title: &str, target: &str) -> Entry {
        Entry {
            kind: Kind::Playlist,
            target: target.into(),
            title: title.into(),
            channel: String::new(),
            duration: None,
            views: None,
            meta: Meta::default(),
        }
    }
}

/// YouTube won't show Mixes (list ids starting with RD, e.g. "My Mix" RDMM<video id>) as
/// playlist pages ("This playlist type is unviewable"); they open from a watch page of
/// their seed video, whose id ends the list id.
pub fn list_url(url: &str) -> String {
    let list = url
        .split(['?', '&'])
        .find_map(|kv| kv.strip_prefix("list="))
        .unwrap_or_default();
    let seed = list
        .get(list.len().saturating_sub(11)..)
        .unwrap_or_default();
    if url.starts_with(SITE) && list.starts_with("RD") && list.len() > 11 && is_video_id(seed) {
        format!("{SITE}watch?v={seed}&list={list}")
    } else {
        url.to_string()
    }
}

/// The fixed entries of the Library tab.
pub fn library() -> Vec<Entry> {
    vec![
        Entry::folder("Watch later", ":ytwatchlater"),
        Entry::folder("Liked videos", ":ytfav"),
        Entry::folder("History", ":ythistory"),
        Entry::folder("Your playlists", "https://www.youtube.com/feed/playlists"),
        Entry::folder(
            "Subscribed channels",
            "https://www.youtube.com/feed/channels",
        ),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchKind {
    Videos,
    Playlists,
    Channels,
}

impl SearchKind {
    pub fn label(self) -> &'static str {
        match self {
            SearchKind::Videos => "videos",
            SearchKind::Playlists => "playlists",
            SearchKind::Channels => "channels",
        }
    }

    pub fn next(self) -> Self {
        match self {
            SearchKind::Videos => SearchKind::Playlists,
            SearchKind::Playlists => SearchKind::Channels,
            SearchKind::Channels => SearchKind::Videos,
        }
    }

    /// The yt-dlp input that runs this search.
    pub fn target(self, query: &str, count: usize) -> String {
        // `sp` is YouTube's result-type filter.
        let filter = match self {
            SearchKind::Videos => return format!("ytsearch{count}:{query}"),
            SearchKind::Playlists => "EgIQAw%3D%3D",
            SearchKind::Channels => "EgIQAg%3D%3D",
        };
        format!("{SITE}results?search_query={}&sp={filter}", encode(query))
    }
}

/// Percent-encode a query string value.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct Stream {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct StreamInfo {
    /// The page the streams were resolved from.
    pub page: String,
    pub title: String,
    pub duration: Option<f64>,
    /// width / height of the video
    pub aspect: f64,
    /// The uploader's name (empty when the site names none) and channel page.
    pub channel: String,
    pub channel_url: Option<String>,
    pub video: Stream,
    pub audio: Stream,
}

#[derive(Deserialize)]
struct FlatEntry {
    id: Option<String>,
    url: Option<String>,
    ie_key: Option<String>,
    title: Option<String>,
    channel: Option<String>,
    uploader: Option<String>,
    duration: Option<f64>,
    view_count: Option<f64>,
    #[serde(default)]
    thumbnails: Vec<Thumbnail>,
    description: Option<String>,
    live_status: Option<String>,
    concurrent_view_count: Option<f64>,
    channel_follower_count: Option<f64>,
    uploader_id: Option<String>,
    channel_url: Option<String>,
    uploader_url: Option<String>,
}

#[derive(Deserialize)]
struct Thumbnail {
    url: String,
    width: Option<f64>,
}

/// The smallest listed image that is at least 320 pixels wide (the preview decodes at
/// that size), else the largest. Only https URLs on YouTube's image hosts are kept.
fn pick_thumbnail(thumbs: &[Thumbnail]) -> Option<String> {
    let mut usable: Vec<(f64, String)> = thumbs
        .iter()
        .filter_map(|t| Some((t.width.unwrap_or(0.0), image_url(&t.url)?)))
        .collect();
    usable.sort_by(|a, b| a.0.total_cmp(&b.0));
    let i = usable.iter().position(|(w, _)| *w >= 320.0);
    let i = i.unwrap_or(usable.len().checked_sub(1)?);
    Some(usable.swap_remove(i).1)
}

/// `url` as an https URL if it points at a YouTube image host, else None. The URL goes
/// to ffmpeg, so anything odd in it is refused.
pub fn image_url(url: &str) -> Option<String> {
    let url = match url.strip_prefix("//") {
        Some(rest) => format!("https://{rest}"),
        None => url.to_string(),
    };
    let rest = url.strip_prefix("https://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    let ok_host = host == "yt3.ggpht.com"
        || host == "yt3.googleusercontent.com"
        || host
            .strip_suffix(".ytimg.com")
            .is_some_and(|sub| !sub.is_empty() && sub.bytes().all(|b| b.is_ascii_alphanumeric()));
    let clean = url.len() < 2048
        && url
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\' | b'\''));
    (ok_host && clean).then_some(url)
}

impl FlatEntry {
    fn into_entry(self) -> Option<Entry> {
        let (kind, target) = if self.ie_key.as_deref() == Some("Youtube") {
            (Kind::Video, self.id.filter(|id| is_video_id(id))?)
        } else {
            // Only follow plain youtube.com pages; the URL goes back into yt-dlp.
            let url = self.url?;
            let path = url.strip_prefix(SITE)?;
            if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return None;
            }
            let kind = if path.starts_with("playlist?") {
                Kind::Playlist
            } else if channel_page(&url).is_some() {
                Kind::Channel
            } else {
                return None;
            };
            (kind, url)
        };
        Some(Entry {
            kind,
            target,
            title: self
                .title
                .map_or_else(|| "(untitled)".into(), |t| clean(&t)),
            channel: clean(&self.channel.or(self.uploader).unwrap_or_default()),
            duration: self.duration,
            views: self.view_count.map(|v| v as u64),
            meta: Meta {
                thumbnail: pick_thumbnail(&self.thumbnails),
                description: self
                    .description
                    .map(|d| clean(&d.replace(['\n', '\r'], " ")))
                    .filter(|d| !d.trim().is_empty()),
                live: self.live_status.as_deref() == Some("is_live"),
                watching: self.concurrent_view_count.map(|v| v as u64),
                followers: self.channel_follower_count.map(|v| v as u64),
                handle: self
                    .uploader_id
                    .filter(|h| h.starts_with('@'))
                    .map(|h| clean(&h)),
                channel_url: self
                    .channel_url
                    .or(self.uploader_url)
                    .as_deref()
                    .and_then(channel_page),
            },
        })
    }
}

#[derive(Deserialize)]
struct Info {
    title: Option<String>,
    channel: Option<String>,
    uploader: Option<String>,
    channel_url: Option<String>,
    uploader_url: Option<String>,
    duration: Option<f64>,
    width: Option<f64>,
    height: Option<f64>,
    url: Option<String>,
    http_headers: Option<HashMap<String, String>>,
    requested_formats: Option<Vec<Format>>,
}

#[derive(Deserialize)]
struct Format {
    url: String,
    http_headers: Option<HashMap<String, String>>,
    vcodec: Option<String>,
}

/// `url` if it is a youtube.com channel page (`/channel/…`, `/@…`, `/c/…`, `/user/…`).
/// The URL goes back into yt-dlp, so anything odd in it is refused.
pub fn channel_page(url: &str) -> Option<String> {
    let path = url.strip_prefix(SITE)?;
    let ok = ["channel/", "@", "c/", "user/"]
        .iter()
        .any(|p| path.strip_prefix(p).is_some_and(|rest| !rest.is_empty()))
        && url.len() < 512
        && !url.chars().any(|c| c.is_whitespace() || c.is_control());
    ok.then(|| url.to_string())
}

/// What the preview pane and the cards show beyond the listing: one video's own page.
#[derive(Debug, Clone, Default)]
pub struct Details {
    /// Upload day as (year, month, day).
    pub uploaded: Option<(i32, u32, u32)>,
    pub likes: Option<u64>,
    pub comments: Option<u64>,
    pub followers: Option<u64>,
    pub category: Option<String>,
    pub tags: Vec<String>,
    /// The whole description, one entry per line.
    pub description: Vec<String>,
    pub chapters: usize,
    pub channel_url: Option<String>,
    pub handle: Option<String>,
    pub age_limit: u32,
    /// "unlisted", "private" and the like; None for public videos.
    pub availability: Option<String>,
}

#[derive(Deserialize)]
struct DetailsJson {
    upload_date: Option<String>,
    like_count: Option<f64>,
    comment_count: Option<f64>,
    channel_follower_count: Option<f64>,
    #[serde(default)]
    categories: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    description: Option<String>,
    #[serde(default)]
    chapters: Option<Vec<serde_json::Value>>,
    channel_url: Option<String>,
    uploader_url: Option<String>,
    uploader_id: Option<String>,
    age_limit: Option<f64>,
    availability: Option<String>,
}

/// Limits on what's kept of a description.
const DESCRIPTION_LINES: usize = 80;
const DESCRIPTION_CHARS: usize = 6000;

impl DetailsJson {
    fn into_details(self) -> Details {
        let count = |v: Option<f64>| v.filter(|v| v.is_finite() && *v >= 0.0).map(|v| v as u64);
        let mut left = DESCRIPTION_CHARS;
        let description = self
            .description
            .unwrap_or_default()
            .lines()
            .take(DESCRIPTION_LINES)
            .map(|l| {
                let l: String = clean(l).chars().take(left).collect();
                left -= l.chars().count();
                l
            })
            .collect::<Vec<_>>();
        let mut description = description;
        while description.last().is_some_and(|l| l.trim().is_empty()) {
            description.pop();
        }
        Details {
            uploaded: self.upload_date.as_deref().and_then(parse_ymd),
            likes: count(self.like_count),
            comments: count(self.comment_count),
            followers: count(self.channel_follower_count),
            category: self.categories.first().map(|c| clean(c)),
            tags: self.tags.iter().take(12).map(|t| clean(t)).collect(),
            description,
            chapters: self.chapters.map_or(0, |c| c.len()),
            channel_url: self
                .channel_url
                .or(self.uploader_url)
                .as_deref()
                .and_then(channel_page),
            handle: self
                .uploader_id
                .filter(|h| h.starts_with('@'))
                .map(|h| clean(&h)),
            age_limit: count(self.age_limit).unwrap_or(0) as u32,
            availability: self
                .availability
                .filter(|a| a != "public")
                .map(|a| clean(&a).replace('_', " ")),
        }
    }
}

/// `YYYYMMDD` as (year, month, day).
fn parse_ymd(s: &str) -> Option<(i32, u32, u32)> {
    if s.len() != 8 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (y, m, d) = (
        s[..4].parse().ok()?,
        s[4..6].parse().ok()?,
        s[6..].parse().ok()?,
    );
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then_some((y, m, d))
}

/// One video's details from its page, without resolving streams (about a second).
pub fn details(id: &str) -> Result<Details> {
    if !is_video_id(id) {
        bail!("not a video id");
    }
    let url = format!("{SITE}watch?v={id}");
    let (mut cmd, _cookies) = yt_dlp(&url)?;
    let out = cmd
        .args([
            "--skip-download",
            "--dump-json",
            "--no-warnings",
            "--no-playlist",
        ])
        // The player and stream manifests aren't needed for the page's details.
        .args([
            "--extractor-args",
            "youtube:player_skip=js,configs;skip=dash,hls,translated_subs",
        ])
        .args(["--ignore-no-formats-error", "--", &url])
        .stderr(Stdio::null())
        .output()
        .context("could not run yt-dlp")?;
    if !out.status.success() {
        bail!("details lookup failed");
    }
    let json: DetailsJson = serde_json::from_slice(&out.stdout).context("bad details reply")?;
    Ok(json.into_details())
}

pub fn is_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Entries of a search, feed, playlist or channel, without resolving each video.
pub fn list(target: &str, limit: usize) -> Result<Vec<Entry>> {
    match list_once(target, limit) {
        // Auto-generated "Artist - Topic" channels have no Videos tab; their bare channel
        // page lists the uploads instead.
        Err(e) if e.to_string().contains("does not have a videos tab") => {
            match target.strip_suffix("/videos") {
                Some(bare) => list_once(bare, limit),
                None => Err(e),
            }
        }
        other => other,
    }
}

fn list_once(target: &str, limit: usize) -> Result<Vec<Entry>> {
    let (mut cmd, _cookies) = yt_dlp(target)?;
    let out = cmd
        .args([
            "--flat-playlist",
            "--dump-json",
            "--ignore-errors",
            "--playlist-end",
            &limit.to_string(),
            "--",
            target,
        ])
        .output()
        .context("could not run yt-dlp (is it installed and on PATH?)")?;

    let entries: Vec<Entry> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<FlatEntry>(line).ok())
        .filter_map(FlatEntry::into_entry)
        .collect();

    if entries.is_empty() {
        // Warnings are kept on for this: an empty feed is otherwise all yt-dlp says.
        let stderr = String::from_utf8_lossy(&out.stderr);
        if let Some(msg) = cookie_read_error(&stderr) {
            bail!("{msg}");
        }
        if stderr.contains("cookies are no longer valid") {
            if let Some(Auth::Browser(b)) = auth() {
                forget_browser_cookies();
                bail!("YouTube says the {b} sign-in is no longer valid: try again");
            }
            bail!("{COOKIES_ROTATED}");
        }
        if !out.status.success() {
            let err = last_line(&out.stderr);
            if err.contains("Login details are needed") || err.contains("Sign in to") {
                forget_browser_cookies();
                bail!("this needs a YouTube account: press L to sign in (or the sign-in expired)");
            }
            bail!("yt-dlp: {err}");
        }
    }
    Ok(entries)
}

const COOKIES_ROTATED: &str = "YouTube says this sign-in is no longer valid. A browser that is \
     signed in to Google refreshes the session in the background, even with no YouTube tab \
     open, and that kills exported copies. Export from a private window instead (sign in, \
     open youtube.com/robots.txt, export, close the window), then import with L. ytfx keeps \
     that session fresh by itself.";

/// Videos for radio: YouTube's Mix for `seed` (related videos, starting with it). Some
/// videos have no Mix; then a search for the seed's channel and title stands in.
pub fn radio(seed: &Entry, limit: usize) -> Result<Vec<Entry>> {
    if seed.kind != Kind::Video || !is_video_id(&seed.target) {
        bail!("radio needs a YouTube video");
    }
    let id = &seed.target;
    let videos = |entries: Vec<Entry>| -> Vec<Entry> {
        entries
            .into_iter()
            .filter(|e| e.kind == Kind::Video)
            .collect()
    };
    let mix = list(&format!("{SITE}watch?v={id}&list=RD{id}"), limit).map(videos);
    if mix
        .as_ref()
        .is_ok_and(|m| m.iter().filter(|e| &e.target != id).count() >= 3)
    {
        return mix;
    }
    let query = format!("{} {}", seed.channel, seed.title);
    let found = list(&SearchKind::Videos.target(query.trim(), limit), limit).map(videos);
    match (mix, found) {
        (_, Ok(found)) if !found.is_empty() => Ok(found),
        (Ok(mix), _) => Ok(mix),
        (Err(e), _) => Err(e),
    }
}

/// Resolve a video page URL into direct media stream URLs that ffmpeg can read.
pub fn resolve(url: &str, max_height: usize) -> Result<StreamInfo> {
    let signed_in = signed_in();
    match resolve_as(url, max_height, true) {
        // Signed-in requests need yt-dlp to solve YouTube's JavaScript challenge; when its
        // solver breaks on a new YouTube player, they get no video formats at all, while
        // signed-out requests still do. Retry signed out (fine for public videos).
        Err(e) if signed_in && is_no_formats(&e.to_string()) => {
            resolve_as(url, max_height, false).map_err(|_| outdated_hint(e))
        }
        Err(e) if is_no_formats(&e.to_string()) => Err(outdated_hint(e)),
        other => other,
    }
}

/// No formats at all nearly always means YouTube shipped a player that this yt-dlp can't
/// solve yet; a newer yt-dlp can.
pub(crate) fn outdated_hint(e: anyhow::Error) -> anyhow::Error {
    anyhow!("{e} (yt-dlp is probably outdated: try `brew upgrade yt-dlp` or `yt-dlp -U`)")
}

/// yt-dlp found nothing playable (only storyboard images).
pub(crate) fn is_no_formats(err: &str) -> bool {
    err.contains("Requested format is not available") || err.contains("Only images are available")
}

fn resolve_as(url: &str, max_height: usize, signed_in: bool) -> Result<StreamInfo> {
    // Best video up to `max_height` (skipping AV1, which is slow to decode) plus best audio.
    let h = max_height;
    let format = format!("bv*[height<={h}][vcodec!^=av01]+ba/bv*[height<={h}]+ba/b[height<={h}]/b");
    let (mut cmd, _cookies) = yt_dlp_as(url, signed_in)?;
    let out = cmd
        .args(["-J", "--no-playlist", "--no-warnings", "-f", &format, "--"])
        .arg(url)
        .output()
        .context("could not run yt-dlp (is it installed and on PATH?)")?;
    if !out.status.success() {
        if let Some(msg) = cookie_read_error(&String::from_utf8_lossy(&out.stderr)) {
            bail!("{msg}");
        }
        let err = last_line(&out.stderr);
        if err.contains("not a bot") {
            bail!(
                "YouTube bot check for this video: try `brew upgrade yt-dlp`, a different network/VPN off, or signing in (L)"
            );
        }
        bail!("yt-dlp: {err}");
    }
    let info: Info = serde_json::from_slice(&out.stdout).context("unexpected yt-dlp output")?;

    let (video, audio) = match info.requested_formats {
        Some(formats) => {
            let (mut video, mut audio) = (None, None);
            for f in formats {
                let has_video = f.vcodec.as_deref().is_some_and(|c| c != "none");
                let stream = Stream::new(f.url, f.http_headers)?;
                if has_video && video.is_none() {
                    video = Some(stream);
                } else if audio.is_none() {
                    audio = Some(stream);
                }
            }
            (video, audio)
        }
        None => {
            let url = info
                .url
                .ok_or_else(|| anyhow!("no playable stream found"))?;
            let stream = Stream::new(url, info.http_headers)?;
            (Some(stream.clone()), Some(stream))
        }
    };

    let aspect = match (info.width, info.height) {
        (Some(w), Some(h)) if w > 0.0 && h > 0.0 => w / h,
        _ => 16.0 / 9.0,
    };
    Ok(StreamInfo {
        page: url.to_string(),
        title: info
            .title
            .map_or_else(|| "(untitled)".into(), |t| clean(&t)),
        duration: info.duration,
        aspect,
        channel: clean(&info.channel.or(info.uploader).unwrap_or_default()),
        channel_url: info
            .channel_url
            .or(info.uploader_url)
            .as_deref()
            .and_then(channel_page),
        video: video.ok_or_else(|| anyhow!("no video stream found"))?,
        audio: audio.ok_or_else(|| anyhow!("no audio stream found"))?,
    })
}

impl Stream {
    fn new(url: String, headers: Option<HashMap<String, String>>) -> Result<Self> {
        // ffmpeg understands many protocols (file:, pipe:, ...); only accept remote media.
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            bail!("refusing non-http stream url");
        }
        let headers = headers.unwrap_or_default();
        // Header lines are joined with CRLF for ffmpeg, so a CR/LF inside one would inject more.
        let bad = |s: &String| s.contains(['\r', '\n', '\0']);
        if headers.iter().any(|(k, v)| bad(k) || bad(v)) {
            bail!("refusing malformed http header from yt-dlp");
        }
        Ok(Stream {
            url,
            headers: headers.into_iter().collect(),
        })
    }
}

pub(crate) fn last_line(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut lines = text.lines().rev().filter(|l| !l.trim().is_empty());
    let line = lines
        .clone()
        .find(|l| l.starts_with("ERROR"))
        .or_else(|| lines.next())
        .unwrap_or("unknown error");
    clean(line.trim())
}

/// Strip control and bidi/zero-width characters from remote text before it reaches the
/// terminal; ratatui passes ESC through as-is, so a title could otherwise inject escape sequences.
pub fn clean(s: &str) -> String {
    s.chars().filter(|&c| is_safe_char(c)).collect()
}

/// Not a control (C0/C1) or bidi/zero-width character.
pub fn is_safe_char(c: char) -> bool {
    !c.is_control()
        && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_formats_errors_are_recognised() {
        assert!(is_no_formats(
            "yt-dlp: ERROR: [youtube] Zl-wYoEPOKE: Requested format is not available. Use --list-formats"
        ));
        assert!(!is_no_formats("yt-dlp: ERROR: Video unavailable"));
    }

    #[test]
    fn channel_pages_are_validated() {
        assert!(channel_page("https://www.youtube.com/@INEXED").is_some());
        assert!(channel_page("https://www.youtube.com/channel/UCC--Uf_xQNlCcbJEWF6Ijjg").is_some());
        assert!(channel_page("https://www.youtube.com/@").is_none());
        assert!(channel_page("https://evil.example/@x").is_none());
        assert!(channel_page("https://www.youtube.com/watch?v=x").is_none());
        assert!(channel_page("https://www.youtube.com/@a b").is_none());
    }

    #[test]
    fn details_are_parsed_and_cleaned() {
        let json = r#"{"upload_date":"20241031","like_count":26467,"comment_count":891,
            "channel_follower_count":48800,"categories":["Music"],"tags":["a","b"],
            "description":"line one\n\u001b[31mred\n\n","chapters":[{},{}],
            "channel_url":"https://www.youtube.com/channel/UCx","uploader_id":"@x",
            "age_limit":18,"availability":"needs_auth"}"#;
        let d: DetailsJson = serde_json::from_str(json).unwrap();
        let d = d.into_details();
        assert_eq!(d.uploaded, Some((2024, 10, 31)));
        assert_eq!(
            (d.likes, d.comments, d.followers),
            (Some(26467), Some(891), Some(48800))
        );
        assert_eq!(d.category.as_deref(), Some("Music"));
        assert_eq!(d.description, ["line one", "[31mred"]);
        assert_eq!(d.chapters, 2);
        assert_eq!(
            d.channel_url.as_deref(),
            Some("https://www.youtube.com/channel/UCx")
        );
        assert_eq!(d.age_limit, 18);
        assert_eq!(d.availability.as_deref(), Some("needs auth"));
        assert_eq!(parse_ymd("2024130x"), None);
    }

    #[test]
    fn clean_strips_escape_sequences() {
        assert_eq!(clean("a\x1b]52;c;aGk=\x07b\u{202e}c\td"), "a]52;c;aGk=bcd");
        assert_eq!(clean("Phonk ☠ mix 日本"), "Phonk ☠ mix 日本");
    }

    #[test]
    fn stream_rejects_bad_urls_and_headers() {
        assert!(Stream::new("file:///etc/passwd".into(), None).is_err());
        let crlf = HashMap::from([("User-Agent".to_string(), "x\r\nHost: evil".to_string())]);
        assert!(Stream::new("https://a.b/v".into(), Some(crlf)).is_err());
        assert!(Stream::new("https://a.b/v".into(), None).is_ok());
    }

    fn flat(json: &str) -> Option<Entry> {
        serde_json::from_str::<FlatEntry>(json)
            .unwrap()
            .into_entry()
    }

    #[test]
    fn flat_entries_are_classified_and_validated() {
        let v = flat(r#"{"ie_key":"Youtube","id":"dQw4w9WgXcQ","title":"t"}"#).unwrap();
        assert_eq!((v.kind, v.target.as_str()), (Kind::Video, "dQw4w9WgXcQ"));
        assert!(flat(r#"{"ie_key":"Youtube","id":"--exec=x"}"#).is_none());

        let p =
            flat(r#"{"ie_key":"YoutubeTab","url":"https://www.youtube.com/playlist?list=PL1"}"#);
        assert_eq!(p.unwrap().kind, Kind::Playlist);
        let c =
            flat(r#"{"ie_key":"YoutubeTab","url":"https://www.youtube.com/channel/UC1"}"#).unwrap();
        assert_eq!(c.kind, Kind::Channel);
        assert_eq!(
            c.list_target(),
            "https://www.youtube.com/channel/UC1/videos"
        );

        for bad in [
            "https://evil.example/playlist?list=PL1",
            "file:///etc/passwd",
            "https://www.youtube.com/playlist?list=PL1 --exec x",
        ] {
            let json = format!(r#"{{"ie_key":"YoutubeTab","url":"{bad}"}}"#);
            assert!(flat(&json).is_none(), "{bad}");
        }
    }

    #[test]
    fn thumbnails_only_come_from_youtube_image_hosts() {
        assert_eq!(
            image_url("//yt3.ggpht.com/abc=s176").as_deref(),
            Some("https://yt3.ggpht.com/abc=s176")
        );
        assert!(image_url("https://i.ytimg.com/vi/x/hq720.jpg?sqp=a&rs=b").is_some());
        for bad in [
            "http://i.ytimg.com/vi/x/a.jpg",
            "https://evil.example/i.ytimg.com/a.jpg",
            "https://i.ytimg.com.evil.example/a.jpg",
            "https://a.b.ytimg.com/a.jpg",
            "https://i.ytimg.com/a b.jpg",
            "file:///etc/passwd",
        ] {
            assert!(image_url(bad).is_none(), "{bad}");
        }
        let e = flat(
            r#"{"ie_key":"Youtube","id":"dQw4w9WgXcQ","live_status":"is_live","thumbnails":[
                {"url":"https://i.ytimg.com/vi/dQw4w9WgXcQ/s.jpg","width":168},
                {"url":"https://i.ytimg.com/vi/dQw4w9WgXcQ/m.jpg","width":360},
                {"url":"https://i.ytimg.com/vi/dQw4w9WgXcQ/l.jpg","width":720}]}"#,
        )
        .unwrap();
        assert_eq!(
            e.thumbnail_url().unwrap(),
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/m.jpg"
        );
        assert!(e.meta.live);
        // No usable listed image: videos fall back to the standard one.
        let e = flat(r#"{"ie_key":"Youtube","id":"dQw4w9WgXcQ","thumbnails":[{"url":"https://x.example/a"}]}"#)
            .unwrap();
        assert_eq!(
            e.thumbnail_url().unwrap(),
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/mqdefault.jpg"
        );
    }

    #[test]
    fn auth_only_goes_to_youtube() {
        for t in [
            ":ytrec",
            "ytsearch5:x",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://music.youtube.com/playlist?list=PL1",
        ] {
            assert!(is_youtube_target(t), "{t}");
        }
        for t in [
            "https://evil.example/youtube.com/@x",
            "https://www.youtube.com.evil.example/",
            "https://user@www.youtube.com.evil.example/",
            "https://www.youtube.com@evil.example/",
            "file:///etc/passwd",
        ] {
            assert!(!is_youtube_target(t), "{t}");
        }
    }

    #[test]
    fn cookie_copies_are_private_and_removed() {
        let src = std::env::temp_dir().join(format!("ytfx-test-src-{}.txt", std::process::id()));
        fs::write(&src, "x").unwrap();
        let copy = CookieCopy::new(&src).unwrap();
        let path = copy.path.clone();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(copy);
        assert!(!path.exists());
        fs::remove_file(src).unwrap();
    }

    #[test]
    fn mixes_open_from_their_seed_video() {
        assert_eq!(
            list_url("https://www.youtube.com/playlist?list=RDMMaObqW1dRVm8"),
            "https://www.youtube.com/watch?v=aObqW1dRVm8&list=RDMMaObqW1dRVm8"
        );
        let normal = "https://www.youtube.com/playlist?list=PLGBKsNyGY-afUo7nfXwctjuJgCtqrYI6Q";
        assert_eq!(list_url(normal), normal);
    }

    #[test]
    fn reads_chromium_password_store() {
        let flags = "--ozone-platform=wayland\n# --password-store=basic\n--password-store=gnome-libsecret\n";
        assert_eq!(password_store(flags).as_deref(), Some("gnome-libsecret"));
        assert_eq!(password_store("--no-default-browser-check\n"), None);
        assert_eq!(browser_spec("firefox"), "firefox");
        assert_eq!(
            browser_spec("chromium+kwallet6:Profile 1"),
            "chromium+kwallet6:Profile 1"
        );
        assert!(cookie_read_error("WARNING: cannot decrypt v11 cookies: no key found").is_some());
        assert!(cookie_read_error("ERROR: Item does not exist!").is_some());
        assert!(cookie_read_error("ERROR: Item is locked!").is_some());
        assert!(cookie_read_error("ERROR: Login details are needed").is_none());
    }

    #[test]
    fn browser_cookies_are_trimmed_to_youtube() {
        let all = "# Netscape HTTP Cookie File\n\
            .youtube.com\tTRUE\t/\tTRUE\t0\tSAPISID\ta\n\
            #HttpOnly_music.youtube.com\tFALSE\t/\tTRUE\t0\tPREF\tb\n\
            .google.com\tTRUE\t/\tTRUE\t0\tSID\tsecret\n\
            .evilyoutube.com\tTRUE\t/\tTRUE\t0\tSAPISID\tevil\n\
            # a comment\n";
        assert_eq!(
            youtube_only(all),
            "# Netscape HTTP Cookie File\n\
             .youtube.com\tTRUE\t/\tTRUE\t0\tSAPISID\ta\n\
             #HttpOnly_music.youtube.com\tFALSE\t/\tTRUE\t0\tPREF\tb\n"
        );
    }

    #[test]
    fn refreshed_youtube_cookies_are_merged_back() {
        let line = |d: &str, n: &str, v: &str| format!("{d}\tTRUE\t/\tTRUE\t1900000000\t{n}\t{v}");
        let header = "# Netscape HTTP Cookie File\n";
        let current = format!(
            "{header}{}\n{}\n",
            line(".youtube.com", "SID", "a"),
            line(".youtube.com", "SIDCC", "old")
        );
        let before = current.clone();
        let after = format!(
            "{header}{}\n{}\n{}\n{}\n",
            line(".youtube.com", "SID", "a"),
            line(".youtube.com", "SIDCC", "new"),
            line(".youtube.com", "YSC", "x"),
            line(".evil.example", "track", "y"),
        );
        let merged = merge_cookies(&current, &before, &after).unwrap();
        assert!(merged.contains("SIDCC\tnew") && !merged.contains("SIDCC\told"));
        assert!(merged.contains("YSC\tx") && !merged.contains("evil"));
        assert!(merged.starts_with(header));
        assert_eq!(merge_cookies(&current, &before, &before), None);
    }

    #[test]
    fn search_targets() {
        assert_eq!(SearchKind::Videos.target("a b", 5), "ytsearch5:a b");
        assert_eq!(
            SearchKind::Playlists.target("lo-fi & chill", 5),
            "https://www.youtube.com/results?search_query=lo-fi%20%26%20chill&sp=EgIQAw%3D%3D"
        );
    }

    /// Needs network: `cargo test topic_channel -- --ignored`
    #[test]
    #[ignore]
    fn topic_channel_lists_uploads() {
        let topic = flat(
            r#"{"ie_key":"YoutubeTab","url":"https://www.youtube.com/channel/UCRr1xG_2WIDs18a6cIiCxeA"}"#,
        )
        .unwrap();
        let entries = list(&topic.list_target(), 5).unwrap();
        assert!(!entries.is_empty() && entries.iter().all(|e| e.kind == Kind::Video));
    }
}
