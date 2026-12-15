mod account;
mod analysis;
mod audio;
mod clipboard;
mod download;
mod effects;
mod gpu;
mod graphics;
mod history;
mod innertube;
mod kitty;
mod media;
mod player;
mod preview;
mod queue;
mod resume;
mod settings;
mod sixel;
mod textinput;
mod ui;
mod votes;
mod youtube;

use std::io::{BufWriter, Stdout, stdout};
use std::ops::RangeInclusive;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::terminal::{
    self as crossterm_terminal, BeginSynchronizedUpdate, EndSynchronizedUpdate,
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::crossterm::{cursor, execute, queue};
use ratatui::layout::{Position, Rect};
use ratatui::widgets::ListState;

use account::Account;
use analysis::{Analyzer, SLICE_HZ, SLICES};
use audio::AudioOut;
use effects::{
    BRIGHTNESS_MAX, BRIGHTNESS_MIN, BRIGHTNESS_STEP, Backdrop, BarTracker, Drive, Effects, Fx,
    PRESETS, Rng,
};
use graphics::Graphics;
use history::History;
use kitty::Kitty;
use media::Media;
use player::Player;
use queue::{Queue, RADIO_LOW};
use resume::Resume;
use sixel::Sixel;
use textinput::TextInput;
use youtube::{Entry, Kind, SearchKind, StreamInfo};

type Term = Terminal<CrosstermBackend<BufWriter<Stdout>>>;

const SEARCH_COUNT: usize = 25;
/// Most entries fetched for a feed, playlist or channel.
const LIST_LIMIT: usize = 100;
/// Rows one mouse wheel step scrolls the preview pane's text.
const PREVIEW_SCROLL: u16 = 3;
/// Video details kept in memory, and lookups running at once (each is a yt-dlp run).
const DETAILS_CACHE: usize = 400;
const DETAILS_JOBS: usize = 3;
const MIX_LIMIT: usize = 25;
const SEEK_STEP: f64 = 10.0;
/// How long the HUD shows what a download said.
const NOTICE_FOR: Duration = Duration::from_secs(6);
/// The media "previous" key restarts the video when it is further in than this (seconds);
/// otherwise it goes to the video before.
const RESTART_WITHIN: f64 = 3.0;
/// How often the playing video's position is saved, in case ytfx doesn't exit cleanly.
const RESUME_SAVE_EVERY: Duration = Duration::from_secs(15);
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(300);
/// Check for baked-in black bars every this many frames.
const CROP_EVERY: u64 = 8;
/// Consecutive videos that may fail to play before the queue stops.
const MAX_FAILS: u32 = 3;
/// Resolve the next video once the current one has played this long.
const PREFETCH_AFTER: f64 = 5.0;
/// Stream URLs expire after a few hours; don't use older prefetched ones.
const PREFETCH_MAX_AGE: Duration = Duration::from_secs(3600);
const RADIO_RETRY: Duration = Duration::from_secs(3);
/// Fetches in a row that found nothing new before radio gives up waiting.
const RADIO_MAX_MISSES: u32 = 5;
/// Video heights in pixels for the graphics renderer (r / R cycle through them).
pub const RES_STEPS: [usize; 8] = [144, 240, 360, 480, 720, 1080, 1440, 2160];
const DEFAULT_RES: usize = 3;

const USAGE: &str = "\
ytfx - terminal YouTube browser with bass-synced edit effects

usage: ytfx [options] [search terms | youtube url]

options:
  --fps <n>          video/render frame rate (default 30)
  --res <height>     video resolution for the graphics renderer:
                     144, 240, 360, 480 (default), 720, 1080, 1440 or 2160
  --renderer <name>  auto (default), kitty or sixel (pixel graphics), blocks (text cells)
  --max-width <n>    max video width in columns for the blocks renderer (default 200)
  --no-sync          start with sync off
  --no-gpu           run the effects and video decoding on the CPU
  --no-hwdec         decode video on the CPU (the effects still use the GPU)
  --volume <0-200>   start volume in percent (default 80)
  --cookies <file>   use a Netscape cookies.txt for this session only
  --cookies-from-browser <name>
                     let yt-dlp read this browser's cookies, this session only
  -h, --help         show this help

To stay signed in, press L in the app.
Needs yt-dlp and ffmpeg on PATH, and a truecolor terminal.";

/// What a mouse drag on the frequency panel does.
#[derive(Clone, Copy, PartialEq, Debug)]
enum FreqDrag {
    /// Selects from `freq_anchor` to the slice under the pointer.
    Select,
    /// Sets sensitivities. The last (slice, value), to fill in the columns a fast drag
    /// skips.
    Paint(usize, f32),
}

/// The two pages of the effects menu.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum FxPage {
    Effects,
    /// Hit sensitivity per 50 Hz slice.
    Freq,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Renderer {
    /// Half-block characters: works everywhere, 2 pixels per cell.
    Blocks,
    /// Real pixels at a chosen resolution (kitty graphics protocol or sixel).
    Graphics,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RendererChoice {
    Auto,
    Kitty,
    Sixel,
    Blocks,
}

struct Config {
    fps: u32,
    res: usize,
    renderer: RendererChoice,
    max_width: u16,
    sync: bool,
    volume: f32,
    /// Effects on the GPU, and video decoding on the GPU.
    gpu: bool,
    hwdec: bool,
    initial: Option<String>,
    /// Cookies from the command line; they override the saved account.
    auth: Option<youtube::Auth>,
}

fn parse_args() -> Result<Config> {
    let mut cfg = Config {
        fps: 30,
        res: DEFAULT_RES,
        renderer: RendererChoice::Auto,
        max_width: 200,
        sync: true,
        volume: 0.8,
        gpu: true,
        hwdec: true,
        initial: None,
        auth: None,
    };
    let mut words = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--fps" => {
                cfg.fps = args
                    .next()
                    .context("--fps needs a value")?
                    .parse::<u32>()?
                    .clamp(5, 60)
            }
            "--max-width" => {
                cfg.max_width = args
                    .next()
                    .context("--max-width needs a value")?
                    .parse::<u16>()?
                    .max(16)
            }
            "--res" => {
                let h: usize = args.next().context("--res needs a value")?.parse()?;
                cfg.res = RES_STEPS
                    .iter()
                    .position(|&r| r == h)
                    .with_context(|| format!("--res must be one of {RES_STEPS:?}"))?;
            }
            "--renderer" => {
                cfg.renderer = match args.next().context("--renderer needs a value")?.as_str() {
                    "auto" => RendererChoice::Auto,
                    "kitty" => RendererChoice::Kitty,
                    "sixel" => RendererChoice::Sixel,
                    "blocks" => RendererChoice::Blocks,
                    other => bail!("unknown renderer `{other}` (auto, kitty, sixel, blocks)"),
                }
            }
            "--no-sync" => cfg.sync = false,
            "--no-gpu" => (cfg.gpu, cfg.hwdec) = (false, false),
            "--no-hwdec" => cfg.hwdec = false,
            "--volume" => {
                cfg.volume = args
                    .next()
                    .context("--volume needs a value")?
                    .parse::<f32>()?
                    / 100.0
            }
            "--cookies-from-browser" => {
                let name = args
                    .next()
                    .context("--cookies-from-browser needs a value")?;
                cfg.auth = Some(youtube::Auth::Browser(name));
            }
            "--cookies" => {
                let file = args.next().context("--cookies needs a value")?;
                cfg.auth = Some(youtube::Auth::CookiesFile(file.into()));
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            _ => words.push(arg),
        }
    }
    if !words.is_empty() {
        cfg.initial = Some(words.join(" "));
    }
    Ok(cfg)
}

fn check_tool(name: &str, version_flag: &str) -> Result<()> {
    let ok = Command::new(name)
        .arg(version_flag)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        bail!("`{name}` was not found on PATH (try: brew install {name})");
    }
    Ok(())
}

pub enum Focus {
    Search,
    Results,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Search,
    Home,
    Subs,
    Library,
    Queue,
    History,
    /// App-wide settings: the audio output delay.
    Settings,
}

impl Tab {
    pub const ALL: [Tab; 7] = [
        Tab::Search,
        Tab::Home,
        Tab::Subs,
        Tab::Library,
        Tab::Queue,
        Tab::History,
        Tab::Settings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Search => "search",
            Tab::Home => "home",
            Tab::Subs => "subscriptions",
            Tab::Library => "library",
            Tab::Queue => "queue",
            Tab::History => "history",
            Tab::Settings => "settings",
        }
    }

    fn root(self) -> ListView {
        match self {
            Tab::Search => ListView::new("results", None),
            Tab::Home => ListView::new("home", Some(youtube::HOME.into())),
            Tab::Subs => ListView::new("subscriptions", Some(youtube::SUBSCRIPTIONS.into())),
            Tab::Library => ListView::fixed("library", youtube::library()),
            Tab::Queue => ListView::fixed("queue", Vec::new()),
            Tab::History => ListView::fixed("history", Vec::new()),
            Tab::Settings => ListView::fixed("settings", Vec::new()),
        }
    }
}

/// One list on screen: search results, a feed, a playlist or a channel's videos.
pub struct ListView {
    pub title: String,
    target: Option<String>,
    pub entries: Vec<Entry>,
    pub state: ListState,
    pub loading: bool,
    pub loaded: bool,
    /// Error or empty-list message.
    pub note: Option<(String, bool)>,
    token: u64,
}

impl ListView {
    fn new(title: &str, target: Option<String>) -> Self {
        ListView {
            title: title.into(),
            target,
            entries: Vec::new(),
            state: ListState::default(),
            loading: false,
            loaded: false,
            note: None,
            token: 0,
        }
    }

    fn fixed(title: &str, entries: Vec<Entry>) -> Self {
        let mut v = ListView::new(title, None);
        v.state.select((!entries.is_empty()).then_some(0));
        v.entries = entries;
        v.loaded = true;
        v
    }

    pub fn selected(&self) -> Option<(usize, &Entry)> {
        let i = self.state.selected()?;
        Some((i, self.entries.get(i)?))
    }
}

pub enum AccountUi {
    Menu,
    /// Typing the path of a cookies.txt.
    Path(TextInput),
    /// Picking a browser from account::BROWSERS.
    Browser(usize),
}

/// What the video menu's first page offers: its key and what it does.
pub const VIDEO_ACTIONS: [(char, &str); 4] = [
    ('l', "like"),
    ('d', "dislike"),
    ('r', "remove my like or dislike"),
    ('p', "save to playlists…"),
];

/// The menu of things to do with one video on YouTube: rate it, put it in playlists.
pub struct VideoMenu {
    pub id: String,
    pub title: String,
    pub page: MenuPage,
    /// What the last action said (message, is_error).
    pub msg: Option<(String, bool)>,
}

pub enum MenuPage {
    /// The selected row of `VIDEO_ACTIONS`.
    Actions(usize),
    Playlists {
        /// None until YouTube has answered.
        list: Option<Vec<innertube::Playlist>>,
        sel: usize,
        /// The request that is running, and the row it changes (None: the list itself).
        pending: Option<(u64, Option<usize>)>,
    },
}

/// Results of background yt-dlp work, tagged with the token of the request.
enum Msg {
    Listed(u64, Result<Vec<Entry>>),
    Resolved(u64, Result<StreamInfo>),
    Mix(u64, Result<Vec<Entry>>),
    /// A thumbnail: its URL, decode size and pixels.
    Thumb(String, (usize, usize), Result<Vec<u8>>),
    /// Like and dislike counts for a video id.
    Votes(String, Result<votes::Votes>),
    /// Upload date, description and the like for a video id.
    Details(String, Result<youtube::Details>),
    /// A download finished: the saved file.
    Downloaded(u64, Result<std::path::PathBuf>),
    /// A like or dislike went through: what to tell the user.
    Rated(Result<String>),
    /// The account's playlists, for the video menu.
    Playlists(u64, Result<Vec<innertube::Playlist>>),
    /// A video went into a playlist or out of it: what to tell the user.
    PlaylistEdited(u64, Result<String>),
}

/// A download that is running.
struct Saving {
    token: u64,
    /// The page of the video it saves.
    page: String,
    what: download::What,
    job: download::Job,
}

/// The next queued video, resolved ahead of time so it starts without a wait.
struct Prefetch {
    id: String,
    token: u64,
    height: usize,
    at: Instant,
    result: Option<Result<StreamInfo>>,
}

struct RadioStart {
    seed: Entry,
    /// Start playing the seed (from the browser), or keep the current video (from the player).
    play: bool,
}

pub struct App {
    cfg: Config,
    pub tab: Tab,
    /// Per tab, the root list and the lists opened from it.
    pub tabs: [Vec<ListView>; Tab::ALL.len()],
    pub focus: Focus,
    pub query: TextInput,
    /// Where the search field's text is on screen, for mouse clicks. Set while drawing.
    pub search_rect: Option<Rect>,
    pub search_kind: SearchKind,
    pub queue: Queue,
    pub queue_state: ListState,
    /// Videos played here, newest first; shown in the history tab.
    history: History,
    /// (message, is_error)
    pub status: Option<(String, bool)>,
    /// Work the user is waiting for, shown as a spinner overlay.
    pub busy: Option<String>,
    pub account_ui: Option<AccountUi>,
    pub account_msg: Option<(String, bool)>,
    /// The open video menu (like, dislike, playlists).
    pub video_menu: Option<VideoMenu>,
    /// How we're signed in, if at all.
    pub signed_in: Option<String>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    next_token: u64,
    resolving: Option<u64>,
    prefetch: Option<Prefetch>,
    mix_token: Option<u64>,
    radio_start: Option<RadioStart>,
    radio_retry_at: Option<Instant>,
    radio_misses: u32,
    /// Playback ran out and radio is fetching more.
    awaiting_radio: bool,
    fails: u32,
    /// A playback session is running (possibly between videos).
    pub active: bool,
    /// The video screen is shown; otherwise the browser is, with playback continuing.
    pub show_video: bool,
    pub audio: AudioOut,
    pub player: Option<Player>,
    pub effects: Effects,
    pub analyzer: Analyzer,
    pub drive: Drive,
    /// The beat pulse from the audio (even with sync off), for the settings tab's
    /// beat light.
    pub heard_pulse: f32,
    /// How long the audio output takes to be heard (Bluetooth headphones: 150-300 ms).
    /// The video and the effects wait this long.
    pub audio_delay_ms: u32,
    pub sync: bool,
    pub preset: usize,
    pub show_hud: bool,
    pub show_help: bool,
    /// The effects side menu is open, its selected effect (index into `Fx::ALL`) and
    /// first visible row.
    pub fx_menu: bool,
    pub fx_cursor: usize,
    pub fx_scroll: usize,
    /// Which page of the menu shows, and the selected slice and first visible column
    /// of the frequency panel.
    pub fx_page: FxPage,
    pub freq_cursor: usize,
    pub freq_scroll: usize,
    /// The other end of a selection of slices, from here to `freq_cursor`.
    pub freq_anchor: Option<usize>,
    /// Set by ui::draw for mouse clicks: the FX button, the menu's inside, and which
    /// effect each menu row shows (screen row, index into `Fx::ALL`).
    pub fx_button: Option<Rect>,
    /// The HUD button that turns every effect off and on again.
    pub bypass_button: Option<Rect>,
    /// All effects off: frames show as they come, the picked effects stay picked.
    pub bypass: bool,
    /// Play the video over and over (kept for the next video too).
    pub looping: bool,
    /// The HUD button that turns looping on and off.
    pub loop_button: Option<Rect>,
    /// The HUD buttons that save the video and its audio to the downloads folder.
    pub save_video_button: Option<Rect>,
    pub save_audio_button: Option<Rect>,
    downloads: Vec<Saving>,
    /// What the last download said (message, is_error) and when, for the HUD.
    notice: Option<(String, bool, Instant)>,
    /// Picture brightness in percent, applied after the effects (also with them off).
    pub brightness: u32,
    /// The HUD buttons that make the picture darker and brighter.
    pub dimmer_button: Option<Rect>,
    pub brighter_button: Option<Rect>,
    pub fx_menu_rect: Option<Rect>,
    pub fx_rows: Vec<(u16, usize)>,
    /// The menu's page tabs and where the frequency panel's parts are.
    pub fx_tabs: Vec<(Rect, FxPage)>,
    pub freq_geom: Option<ui::FreqGeom>,
    /// What the mouse drag on the frequency panel that is going on does.
    freq_drag: Option<FreqDrag>,
    /// What's shown: the effects output, on a backdrop canvas when `fill` is on.
    pub frame_out: Vec<u8>,
    pub frame_dims: (usize, usize),
    /// Bumped whenever `frame_out` changes, so an unchanged frame isn't sent again.
    frame_gen: u64,
    fx_out: Vec<u8>,
    /// While paused: what the shown frame was made from. Effects only run again when
    /// this changes (a seek, another effect set, a resize), not on every tick.
    paused_key: Option<u64>,
    backdrop: Backdrop,
    /// Fill space around the video with a blurred, darkened copy of it.
    pub fill: bool,
    /// Picture area inside black bars baked into the video.
    bars: BarTracker,
    /// The picture inside the bars, cut out of the decoded frame for the effects.
    crop_buf: Vec<u8>,
    pub renderer: Renderer,
    /// Present when the terminal can show pixel graphics (kitty protocol or sixel).
    graphics: Option<Graphics>,
    pub res: usize,
    /// Cell height / width in pixels, used to keep the picture's aspect ratio.
    pub cell_aspect: f64,
    /// Cell width and height in pixels, when the terminal reports them.
    cell_px: (u16, u16),
    /// Where ui::draw placed the video this frame (graphics renderer only).
    pub image_rect: Option<Rect>,
    /// Preview pane next to the browser lists (when the terminal is wide enough).
    pub show_preview: bool,
    pub thumbs: preview::Thumbs,
    pub votes: preview::Cache<votes::Votes>,
    pub details: preview::Cache<youtube::Details>,
    /// Set by ui::draw: video ids whose details are on screen, most wanted first.
    pub detail_wants: Vec<String>,
    /// Set by ui::draw: the "channel" button of the preview pane or the player's HUD,
    /// for mouse clicks.
    pub channel_button: Option<Rect>,
    /// Set by ui::draw: the preview pane's text under the thumbnail, for the mouse wheel.
    pub preview_text: Option<Rect>,
    /// Rows the preview pane's text is scrolled by, and the entry it belongs to (a new
    /// selection starts at the top).
    pub preview_scroll: u16,
    pub preview_for: Option<String>,
    /// Set by ui::draw: the thumbnails on screen and their decode sizes, most wanted first.
    pub thumb_wants: Vec<(String, (usize, usize))>,
    /// Set by ui::draw: the video ids on screen whose votes the cards show.
    pub vote_wants: Vec<String>,
    /// Set by ui::draw: where the graphics renderer should put thumbnails (by URL).
    pub images: Vec<(Rect, String)>,
    /// Set by ui::draw: the browser grid's columns and visible rows, for paging keys.
    pub grid: (usize, usize),
    pub ticks: u64,
    area: Rect,
    tap: Vec<f32>,
    /// Samples heard in all at the last tap snapshot (see `AudioShared::tap_snapshot`).
    tap_heard: u64,
    resize_at: Option<Instant>,
    rng: Rng,
    free_pulse: f32,
    /// OS media keys, headphone buttons and the "Now Playing" widget.
    media: Media,
    /// Where videos were left off.
    resume: Resume,
    /// The next video to start was picked on its own (not from a playlist, feed, queue
    /// or radio), so it picks up where it was left off.
    resume_next: bool,
    /// The video id the player plays, for remembering where it stopped.
    player_video: Option<String>,
    /// When the playing video's position was last saved.
    resume_saved_at: Instant,
    quit: bool,
}

impl App {
    fn new(
        cfg: Config,
        audio: AudioOut,
        signed_in: Option<String>,
        graphics: Option<Graphics>,
    ) -> Self {
        let analyzer = Analyzer::new(audio.rate);
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0x2545_f491_4f6c_dd1d, |d| d.as_nanos() as u64);
        let (tx, rx) = mpsc::channel();
        let (media, media_error) = Media::new();
        let mut app = App {
            sync: cfg.sync,
            tab: Tab::Search,
            tabs: Tab::ALL.map(|t| vec![t.root()]),
            focus: Focus::Search,
            query: TextInput::default(),
            search_rect: None,
            search_kind: SearchKind::Videos,
            queue: Queue::default(),
            queue_state: ListState::default(),
            history: History::load(),
            status: None,
            busy: None,
            account_ui: None,
            account_msg: None,
            video_menu: None,
            signed_in,
            tx,
            rx,
            next_token: 0,
            resolving: None,
            prefetch: None,
            mix_token: None,
            radio_start: None,
            radio_retry_at: None,
            radio_misses: 0,
            awaiting_radio: false,
            fails: 0,
            active: false,
            show_video: false,
            audio,
            player: None,
            effects: Effects::new(&PRESETS[0]),
            analyzer,
            drive: Drive::default(),
            heard_pulse: 0.0,
            audio_delay_ms: 0,
            preset: 0,
            show_hud: true,
            show_help: false,
            fx_menu: false,
            fx_cursor: 0,
            fx_scroll: 0,
            fx_page: FxPage::Effects,
            freq_cursor: 0,
            freq_scroll: 0,
            freq_anchor: None,
            fx_button: None,
            bypass_button: None,
            bypass: false,
            looping: false,
            loop_button: None,
            save_video_button: None,
            save_audio_button: None,
            downloads: Vec::new(),
            notice: None,
            brightness: 100,
            dimmer_button: None,
            brighter_button: None,
            fx_menu_rect: None,
            fx_rows: Vec::new(),
            fx_tabs: Vec::new(),
            freq_geom: None,
            freq_drag: None,
            frame_out: Vec::new(),
            frame_dims: (0, 0),
            frame_gen: 0,
            fx_out: Vec::new(),
            paused_key: None,
            backdrop: Backdrop::default(),
            fill: true,
            bars: BarTracker::default(),
            crop_buf: Vec::new(),
            renderer: if graphics.is_some() {
                Renderer::Graphics
            } else {
                Renderer::Blocks
            },
            graphics,
            res: cfg.res,
            cell_aspect: 2.0,
            cell_px: (0, 0),
            image_rect: None,
            show_preview: true,
            thumbs: preview::Thumbs::default(),
            votes: votes::cache(),
            details: preview::Cache::new(DETAILS_CACHE, DETAILS_JOBS),
            detail_wants: Vec::new(),
            channel_button: None,
            preview_text: None,
            preview_scroll: 0,
            preview_for: None,
            thumb_wants: Vec::new(),
            vote_wants: Vec::new(),
            images: Vec::new(),
            grid: (1, 1),
            ticks: 0,
            area: Rect::default(),
            tap: Vec::new(),
            tap_heard: 0,
            resize_at: None,
            rng: Rng::new(seed),
            free_pulse: 0.0,
            media,
            resume: Resume::load(),
            resume_next: false,
            player_video: None,
            resume_saved_at: Instant::now(),
            quit: false,
            cfg,
        };
        if let Some(e) = media_error {
            app.status = Some((e, true));
        }
        app.apply_settings(settings::load());
        app.sync_history();
        if let Some(q) = app.cfg.initial.take() {
            app.query.set(&q);
            app.submit_query();
        } else if app.signed_in.is_some() {
            app.switch_tab(Tab::Home);
        }
        app
    }

    // ---- background jobs ----

    fn spawn<T: Send + 'static>(
        &mut self,
        job: impl FnOnce() -> T + Send + 'static,
        wrap: fn(u64, T) -> Msg,
    ) -> u64 {
        self.next_token += 1;
        let token = self.next_token;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(wrap(token, job()));
        });
        token
    }

    fn poll_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Listed(token, result) => self.on_listed(token, result),
                Msg::Resolved(token, result) => self.on_resolved(token, result),
                Msg::Mix(token, result) => self.on_mix(token, result),
                Msg::Thumb(url, size, result) => self
                    .thumbs
                    .done(url, result.map(|data| preview::Thumb::new(data, size))),
                Msg::Votes(id, result) => self.votes.done(id, result),
                Msg::Details(id, result) => self.details.done(id, result),
                Msg::Downloaded(token, result) => self.on_downloaded(token, result),
                Msg::Rated(result) => match result {
                    Ok(msg) => self.announce(msg, false),
                    Err(e) => self.announce(format!("{e:#}"), true),
                },
                Msg::Playlists(token, result) => self.on_playlists(token, result),
                Msg::PlaylistEdited(token, result) => self.on_playlist_edited(token, result),
            }
        }
    }

    // ---- lists ----

    pub fn view(&self) -> &ListView {
        self.tabs[self.tab as usize]
            .last()
            .expect("tab stacks are never empty")
    }

    fn view_mut(&mut self) -> &mut ListView {
        self.tabs[self.tab as usize]
            .last_mut()
            .expect("tab stacks are never empty")
    }

    /// Fetch the entries of the current tab's top list.
    fn load_view(&mut self) {
        let signed_in = self.signed_in.is_some();
        let view = self.view_mut();
        let Some(target) = view.target.clone() else {
            return;
        };
        if youtube::needs_account(&target) && !signed_in {
            view.note = Some(("sign in to see this: press L".into(), false));
            return;
        }
        let limit = if self.tab == Tab::Search && self.tabs[Tab::Search as usize].len() == 1 {
            SEARCH_COUNT
        } else {
            LIST_LIMIT
        };
        let token = self.spawn(move || youtube::list(&target, limit), Msg::Listed);
        let view = self.view_mut();
        view.token = token;
        view.loading = true;
        view.note = None;
    }

    fn on_listed(&mut self, token: u64, result: Result<Vec<Entry>>) {
        let Some(view) = self
            .tabs
            .iter_mut()
            .flatten()
            .find(|v| v.loading && v.token == token)
        else {
            return;
        };
        view.loading = false;
        view.loaded = true;
        match result {
            Ok(entries) => {
                let empty = match view.target.as_deref() {
                    Some(t) if youtube::needs_account(t) => {
                        "nothing here: if that's unexpected, the sign-in may have expired (L)"
                    }
                    _ => "nothing here",
                };
                view.note = entries.is_empty().then(|| (empty.into(), false));
                view.state.select((!entries.is_empty()).then_some(0));
                view.entries = entries;
            }
            Err(e) => view.note = Some((format!("{e:#}"), true)),
        }
    }

    fn switch_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.focus = Focus::Results;
        let view = self.view();
        if !view.loaded && !view.loading && view.note.is_none() {
            self.load_view();
        }
    }

    fn push_view(&mut self, title: String, target: String) {
        self.tabs[self.tab as usize].push(ListView::new(&title, Some(target)));
        self.load_view();
    }

    fn submit_query(&mut self) {
        let q = self.query.as_str().trim().to_string();
        if q.is_empty() {
            return;
        }
        self.tab = Tab::Search;
        self.tabs[Tab::Search as usize].truncate(1);
        self.focus = Focus::Results;
        self.status = None;
        if q.starts_with("https://") || q.starts_with("http://") {
            self.open_url(q);
            return;
        }
        let kind = self.search_kind;
        let view = self.view_mut();
        view.title = format!("{} for “{q}”", kind.label());
        view.target = Some(kind.target(&q, SEARCH_COUNT));
        view.entries.clear();
        self.load_view();
    }

    /// A pasted URL: playlists and channels open as lists, anything else plays.
    fn open_url(&mut self, url: String) {
        let path = match youtube::is_youtube_target(&url) {
            true => url.split_once("youtube.com/").map_or("", |(_, p)| p),
            false => "",
        };
        let is_list = path.starts_with("playlist?")
            || ["@", "channel/", "c/", "user/"]
                .iter()
                .any(|p| path.starts_with(p));
        if is_list {
            self.push_view("link".into(), youtube::list_url(&url));
            return;
        }
        match video_id(&url) {
            Some(id) => {
                let entry = Entry {
                    kind: Kind::Video,
                    target: id,
                    title: url.clone(),
                    channel: String::new(),
                    duration: None,
                    views: None,
                    meta: Default::default(),
                };
                self.play_single(entry);
            }
            // Not YouTube: yt-dlp may still know the site. No queue for it.
            None => {
                self.queue = Queue::default();
                self.begin_playback();
                self.start_resolve(url.clone(), url, None);
            }
        }
    }

    // ---- playback ----

    fn begin_playback(&mut self) {
        self.active = true;
        self.show_video = true;
        self.fails = 0;
        self.awaiting_radio = false;
        self.resume_next = false;
    }

    /// Play one video on its own: it picks up where it was left off.
    fn play_single(&mut self, entry: Entry) {
        self.queue.set(&[entry], 0);
        self.begin_playback();
        self.resume_next = true;
        self.play_current();
    }

    /// Stop the player, remembering where its video got to.
    fn drop_player(&mut self) {
        self.save_position();
        self.player = None;
        self.player_video = None;
    }

    /// Remember where the playing video is, so playing it on its own again resumes there.
    fn save_position(&mut self) {
        self.resume_saved_at = Instant::now();
        let (Some(p), Some(id)) = (&self.player, &self.player_video) else {
            return;
        };
        if self.resume.note(id, p.position(), p.duration)
            && let Err(e) = self.resume.save()
        {
            self.status = Some((format!("couldn't save the play position: {e:#}"), true));
        }
    }

    fn play_entries(&mut self, entries: &[Entry], start: usize) {
        self.queue.set(entries, start);
        self.begin_playback();
        self.play_current();
    }

    fn play_current(&mut self) {
        let Some(entry) = self.queue.current().cloned() else {
            return;
        };
        self.start_resolve(entry.url(), entry.title, Some(entry.target));
    }

    fn max_height(&self) -> usize {
        // Fetch a source at least as sharp as what we'll show.
        match self.renderer {
            Renderer::Graphics => RES_STEPS[self.res].max(720),
            Renderer::Blocks => 480,
        }
    }

    fn start_resolve(&mut self, url: String, title: String, id: Option<String>) {
        self.drop_player();
        self.frame_dims = (0, 0);
        let short: String = title.chars().take(50).collect();
        self.busy = Some(format!("loading {short}"));

        let height = self.max_height();
        if let Some(id) = &id
            && let Some(pf) = self
                .prefetch
                .take_if(|pf| &pf.id == id && pf.height == height)
        {
            match pf.result {
                Some(Ok(info)) if pf.at.elapsed() < PREFETCH_MAX_AGE => {
                    self.busy = None;
                    self.start_player(info);
                    return;
                }
                None => {
                    // Still resolving: wait for that request instead of starting another.
                    self.resolving = Some(pf.token);
                    return;
                }
                _ => {}
            }
        }
        self.resolving = Some(self.spawn(move || youtube::resolve(&url, height), Msg::Resolved));
    }

    fn on_resolved(&mut self, token: u64, result: Result<StreamInfo>) {
        if self.resolving == Some(token) {
            self.resolving = None;
            self.busy = None;
            match result {
                Ok(info) => self.start_player(info),
                Err(e) => self.track_failed(format!("{e:#}")),
            }
        } else if let Some(pf) = self.prefetch.as_mut().filter(|pf| pf.token == token) {
            pf.result = Some(result);
        }
    }

    fn start_player(&mut self, info: StreamInfo) {
        if !self.active {
            return;
        }
        let size = self.decode_size(self.area, info.aspect);
        let id = self.queue.current().map(|e| e.target.clone());
        // Only a video picked on its own resumes; in a list it starts from the top.
        let start = std::mem::take(&mut self.resume_next)
            .then(|| id.as_deref().and_then(|id| self.resume.get(id)))
            .flatten()
            .filter(|&s| info.duration.is_some_and(|d| s < d));
        match Player::new(info, &self.audio, size, self.cfg.fps, start.unwrap_or(0.0)) {
            Ok(p) => {
                p.set_looping(self.looping);
                self.remember_played(&p);
                self.show_now_playing(&p);
                if let Some(s) = start {
                    self.status = Some((
                        format!("resumed at {} (0: start over)", ui::fmt_time(s)),
                        false,
                    ));
                }
                self.player = Some(p);
                self.player_video = id;
                self.resume_saved_at = Instant::now();
                self.bars.reset();
                self.analyzer.reset();
                self.effects.reset();
            }
            Err(e) => self.track_failed(format!("{e:#}")),
        }
    }

    /// Add the video that just started to the history (YouTube videos only: other sites
    /// have no queue entry to replay from).
    fn remember_played(&mut self, p: &Player) {
        let Some(mut entry) = self.queue.current().cloned() else {
            return;
        };
        // Pasted links use the URL as a stand-in title until the real one is known.
        if entry.title.starts_with("http") && !p.title.is_empty() {
            entry.title = p.title.clone();
        }
        entry.duration = entry.duration.or(p.duration);
        self.history.record(&entry);
        if let Err(e) = self.history.save() {
            self.status = Some((format!("couldn't save history: {e:#}"), true));
        }
        self.sync_history();
    }

    /// Show the video that just started in the OS "Now Playing" widget.
    fn show_now_playing(&mut self, p: &Player) {
        let entry = self.queue.current();
        let title = match entry {
            Some(e) if !e.title.starts_with("http") => e.title.clone(),
            _ if !p.title.is_empty() => p.title.clone(),
            _ => "ytfx".into(),
        };
        self.media.set_track(Some(media::Track {
            title,
            artist: entry.map(|e| e.channel.clone()).unwrap_or_default(),
            cover: entry.and_then(Entry::thumbnail_url),
            duration: p.duration,
        }));
    }

    /// Act on the OS media keys and headphone buttons, and tell the OS what plays.
    fn handle_media(&mut self) {
        for cmd in self.media.poll() {
            self.media_command(cmd);
        }
        let state = match &self.player {
            Some(p) if p.paused() => media::State::Paused(p.position()),
            Some(p) => media::State::Playing(p.position()),
            // Between videos of a queue: still "playing" to the OS, so the keys keep
            // coming here.
            None if self.active => media::State::Playing(0.0),
            None => media::State::Stopped,
        };
        self.media.set_state(state);
        if self.player.as_ref().is_some_and(|p| !p.paused())
            && self.resume_saved_at.elapsed() >= RESUME_SAVE_EVERY
        {
            self.save_position();
        }
    }

    fn media_command(&mut self, cmd: media::Command) {
        use media::Command as C;
        let pos = self.player.as_ref().map(|p| p.position());
        match cmd {
            C::Next => return self.skip(true),
            // Like music players: back to the start first, the video before on a second press.
            C::Previous if pos.is_none_or(|pos| pos <= RESTART_WITHIN) => {
                return self.skip(false);
            }
            C::Stop => return self.stop_playback(None),
            _ => {}
        }
        let (Some(p), Some(pos)) = (self.player.as_mut(), pos) else {
            return;
        };
        let seek = |p: &mut Player, d: f64| p.seek(d).err().map(|e| (format!("{e:#}"), true));
        match cmd {
            C::Play if p.paused() => p.toggle_pause(),
            C::Pause if !p.paused() => p.toggle_pause(),
            C::Toggle => p.toggle_pause(),
            C::OutputChanged if !p.paused() => {
                p.toggle_pause();
                self.status = Some(("paused: the audio output changed".into(), false));
                self.save_position();
            }
            C::Previous => self.status = seek(p, -pos),
            C::SeekBy(d) => self.status = seek(p, d),
            C::SeekTo(at) => self.status = seek(p, at - pos),
            _ => {}
        }
    }

    /// Refresh the history tab's list, keeping the selection on the same video.
    fn sync_history(&mut self) {
        let view = &mut self.tabs[Tab::History as usize][0];
        let selected = view.selected().map(|(_, e)| e.target.clone());
        view.entries = self.history.entries();
        let i = selected
            .and_then(|id| view.entries.iter().position(|e| e.target == id))
            .or_else(|| view.state.selected())
            .map(|i| i.min(view.entries.len().saturating_sub(1)))
            .unwrap_or(0);
        view.state.select((!view.entries.is_empty()).then_some(i));
        view.note = view.entries.is_empty().then(|| {
            (
                "nothing played yet: videos you watch show up here".into(),
                false,
            )
        });
    }

    /// The current video couldn't play: skip it, unless too many failed in a row.
    fn track_failed(&mut self, err: String) {
        self.drop_player();
        self.fails += 1;
        if self.fails < MAX_FAILS && (self.queue.remaining() > 0 || self.queue.radio) {
            self.status = Some((format!("skipped: {err}"), true));
            self.next_track();
        } else {
            self.stop_playback(Some((err, true)));
        }
    }

    /// Move on after the current video, automatically.
    fn next_track(&mut self) {
        self.drop_player();
        self.frame_dims = (0, 0);
        if self.queue.advance().is_some() {
            self.play_current();
        } else if self.queue.radio {
            self.awaiting_radio = true;
            self.radio_retry_at = None;
            self.busy = Some("radio: finding more".into());
        } else {
            self.stop_playback(Some(("finished".into(), false)));
        }
    }

    /// `n` / `N`: skip forward or back by hand.
    fn skip(&mut self, forward: bool) {
        if !self.active || self.resolving.is_some() || self.awaiting_radio {
            return;
        }
        let moved = if forward {
            self.queue.advance().is_some()
        } else {
            self.queue.back().is_some()
        };
        if moved {
            self.fails = 0;
            self.play_current();
        } else if forward && self.queue.radio {
            self.next_track();
        } else {
            let edge = if forward { "last" } else { "first" };
            self.status = Some((format!("this is the {edge} video in the queue"), false));
        }
    }

    fn stop_playback(&mut self, status: Option<(String, bool)>) {
        self.drop_player();
        self.media.set_track(None);
        self.media.set_state(media::State::Stopped);
        self.frame_dims = (0, 0);
        self.active = false;
        self.show_video = false;
        self.resolving = None;
        self.awaiting_radio = false;
        self.busy = None;
        self.focus = Focus::Results;
        self.status = status;
    }

    fn prefetch_next(&mut self) {
        let started = self
            .player
            .as_ref()
            .is_some_and(|p| p.position() > PREFETCH_AFTER);
        let Some(next) = self.queue.peek_next() else {
            return;
        };
        let height = self.max_height();
        if !started
            || self
                .prefetch
                .as_ref()
                .is_some_and(|pf| pf.id == next.target && pf.height == height)
        {
            return;
        }
        let (id, url) = (next.target.clone(), next.url());
        let token = self.spawn(move || youtube::resolve(&url, height), Msg::Resolved);
        self.prefetch = Some(Prefetch {
            id,
            token,
            height,
            at: Instant::now(),
            result: None,
        });
    }

    // ---- radio ----

    fn start_radio(&mut self, seed: Entry, play: bool) {
        if seed.kind != Kind::Video || self.radio_start.is_some() {
            return;
        }
        let from = seed.clone();
        let msg = format!("radio: finding videos like {}", seed.title);
        if play {
            self.busy = Some(msg);
        } else {
            self.status = Some((msg, false));
        }
        self.mix_token = Some(self.spawn(move || youtube::radio(&from, MIX_LIMIT), Msg::Mix));
        self.radio_start = Some(RadioStart { seed, play });
    }

    /// Keep a radio queue topped up from Mixes of recently played videos.
    fn refill_radio(&mut self) {
        let due = self.radio_retry_at.is_none_or(|at| Instant::now() >= at);
        if !self.queue.radio
            || self.mix_token.is_some()
            || self.queue.remaining() >= RADIO_LOW
            || !due
        {
            return;
        }
        let Some(seed) = self.queue.radio_seed(&mut self.rng).cloned() else {
            return;
        };
        self.mix_token = Some(self.spawn(move || youtube::radio(&seed, MIX_LIMIT), Msg::Mix));
    }

    fn on_mix(&mut self, token: u64, result: Result<Vec<Entry>>) {
        if self.mix_token != Some(token) {
            return;
        }
        self.mix_token = None;
        if let Some(start) = self.radio_start.take() {
            self.busy = None;
            match result {
                Ok(mix) if mix.iter().all(|e| e.target == start.seed.target) => {
                    self.status = Some(("radio: found no videos like that one".into(), false));
                }
                Ok(mix) => {
                    self.queue.start_radio(start.seed, mix, &mut self.rng);
                    self.radio_retry_at = None;
                    self.radio_misses = 0;
                    self.status = Some((
                        format!("radio: {} videos queued", self.queue.remaining()),
                        false,
                    ));
                    if start.play {
                        self.begin_playback();
                        self.play_current();
                    }
                }
                Err(e) => self.status = Some((format!("radio: {e:#}"), true)),
            }
            return;
        }

        let added = match result {
            Ok(mix) => self.queue.extend_radio(mix, &mut self.rng),
            Err(e) => {
                self.status = Some((format!("radio: {e:#}"), true));
                0
            }
        };
        if added > 0 {
            self.radio_misses = 0;
            self.radio_retry_at = None;
            if self.awaiting_radio {
                self.awaiting_radio = false;
                self.busy = None;
                self.next_track();
            }
        } else if self.awaiting_radio && self.radio_misses >= RADIO_MAX_MISSES {
            self.stop_playback(Some(("radio ran out of new videos".into(), false)));
        } else {
            // Nothing new from that seed: try another one, backing off while there's no hurry.
            self.radio_misses += 1;
            let delay = if self.awaiting_radio {
                Duration::from_secs(1)
            } else {
                RADIO_RETRY * (1 << self.radio_misses.min(6))
            };
            self.radio_retry_at = Some(Instant::now() + delay);
        }
    }

    // ---- account ----

    fn set_account(&mut self, result: Result<(Account, String)>) {
        match result.and_then(|(account, msg)| Ok((account.auth()?, account, msg))) {
            Ok((auth, account, msg)) => {
                youtube::set_auth(Some(auth));
                self.signed_in = Some(account.describe());
                self.reset_account_tabs();
                self.account_ui = None;
                self.status = Some((msg, false));
                self.switch_tab(Tab::Home);
            }
            Err(e) => self.account_msg = Some((format!("{e:#}"), true)),
        }
    }

    fn sign_out(&mut self) {
        match account::sign_out() {
            Ok(()) => {
                youtube::set_auth(None);
                self.signed_in = None;
                self.reset_account_tabs();
                self.account_msg = Some(("signed out, imported cookies deleted".into(), false));
            }
            Err(e) => self.account_msg = Some((format!("{e:#}"), true)),
        }
    }

    fn reset_account_tabs(&mut self) {
        for tab in [Tab::Home, Tab::Subs, Tab::Library] {
            self.tabs[tab as usize] = vec![tab.root()];
        }
    }

    fn account_key(&mut self, k: KeyEvent) {
        let Some(ui) = self.account_ui.as_mut() else {
            return;
        };
        match ui {
            AccountUi::Menu => match k.code {
                KeyCode::Char('f') => {
                    *ui = AccountUi::Path(TextInput::default());
                    self.account_msg = None;
                }
                KeyCode::Char('b') => {
                    *ui = AccountUi::Browser(0);
                    self.account_msg = None;
                }
                KeyCode::Char('o') => self.sign_out(),
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('L') => {
                    self.account_ui = None;
                    self.account_msg = None;
                }
                _ => {}
            },
            AccountUi::Path(path) => match k.code {
                KeyCode::Esc => *ui = AccountUi::Menu,
                _ if path.handle(k) => {}
                KeyCode::Enter => {
                    let path = account::expand_home(path.as_str());
                    let result = account::import_cookies(&path).map(|n| {
                        let msg = format!(
                            "signed in: kept {n} youtube.com cookies; you can delete the exported file"
                        );
                        (Account::CookiesFile, msg)
                    });
                    self.set_account(result);
                }
                _ => {}
            },
            AccountUi::Browser(i) => match k.code {
                KeyCode::Esc => *ui = AccountUi::Menu,
                KeyCode::Up | KeyCode::Char('k') => *i = i.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    *i = (*i + 1).min(account::BROWSERS.len() - 1)
                }
                KeyCode::Enter => {
                    let account = Account::Browser(account::BROWSERS[*i].into());
                    let result = account::save(&account).map(|()| {
                        let msg = format!("signed in with {}", account.describe());
                        (account, msg)
                    });
                    self.set_account(result);
                }
                _ => {}
            },
        }
    }

    // ---- frame loop ----

    fn tick(&mut self, dt: f32, area: Rect) {
        self.ticks += 1;
        self.area = area;
        self.poll_messages();
        let now = Instant::now();
        let wants = std::mem::take(&mut self.thumb_wants);
        for url in self.thumbs.poll(wants.iter().map(|w| w.0.as_str()), now) {
            let size = wants
                .iter()
                .find(|w| w.0 == url)
                .map_or(preview::WIDE, |w| w.1);
            self.spawn(
                move || {
                    let result = preview::fetch(&url, size);
                    (url, size, result)
                },
                |_, (url, size, result)| Msg::Thumb(url, size, result),
            );
        }
        self.thumb_wants = wants;
        let ids = std::mem::take(&mut self.vote_wants);
        for id in self.votes.poll(ids.iter().map(String::as_str), now) {
            self.spawn(
                move || {
                    let result = votes::fetch(&id);
                    (id, result)
                },
                |_, (id, result)| Msg::Votes(id, result),
            );
        }
        self.vote_wants = ids;
        let ids = std::mem::take(&mut self.detail_wants);
        for id in self.details.poll(ids.iter().map(String::as_str), now) {
            self.spawn(
                move || {
                    let result = youtube::details(&id);
                    (id, result)
                },
                |_, (id, result)| Msg::Details(id, result),
            );
        }
        self.detail_wants = ids;
        if self.active {
            self.refill_radio();
            self.prefetch_next();
        }
        // The sync test only runs on the settings tab.
        let on_settings =
            self.tab == Tab::Settings && !self.show_video && self.account_ui.is_none();
        if self.audio.shared.test_on() && !on_settings {
            self.audio.shared.set_test(false);
        }
        self.audio.shared.set_solo(self.solo());
        self.handle_media();

        let Some(p) = self.player.as_mut() else {
            return;
        };
        if let Err(e) = p.retry_transient() {
            self.status = Some((format!("{e:#}"), true));
        }
        p.update();
        if let Some(end) = p.finished() {
            match end {
                Ok(()) => {
                    self.fails = 0;
                    self.next_track();
                }
                Err(e) => self.track_failed(e),
            }
            return;
        }

        // Restart the video decoder when the terminal size settles on a new value.
        let aspect = p.aspect;
        let want = self.decode_size(area, aspect);
        let Some(p) = self.player.as_mut() else {
            return;
        };
        if want == p.size() || !self.show_video {
            self.resize_at = None;
        } else {
            match self.resize_at {
                None => self.resize_at = Some(Instant::now() + RESIZE_DEBOUNCE),
                Some(at) if Instant::now() >= at => {
                    self.resize_at = None;
                    if let Err(e) = p.resize(want) {
                        self.status = Some((format!("{e:#}"), true));
                    }
                }
                Some(_) => {}
            }
        }

        let paused = p.paused();
        let analysis = if paused {
            self.analyzer.idle(dt)
        } else {
            // Only what was heard since the last frame is new (after a seek the
            // count starts over).
            let heard = self.audio.shared.tap_snapshot(&mut self.tap);
            let new = heard.checked_sub(self.tap_heard).unwrap_or(heard);
            self.tap_heard = heard;
            self.analyzer.update(&self.tap, new as usize)
        };
        self.heard_pulse = analysis.pulse;
        self.drive = if self.sync || paused {
            analysis
        } else {
            self.free_drive(dt)
        };

        if !self.show_video {
            return;
        }
        if let Some(f) = self.player.as_ref().and_then(|p| p.current.as_ref()) {
            let key = paused.then(|| {
                use std::hash::{DefaultHasher, Hash, Hasher};
                let mut h = DefaultHasher::new();
                (
                    f.pts.to_bits(),
                    f.w,
                    f.h,
                    self.effects.enabled(),
                    self.bypass,
                    self.brightness,
                )
                    .hash(&mut h);
                (
                    self.effects.intensity.to_bits(),
                    self.fill,
                    self.bars.crop(f.w, f.h),
                    area,
                )
                    .hash(&mut h);
                (self.renderer == Renderer::Graphics, self.open_menu()).hash(&mut h);
                self.cell_aspect.to_bits().hash(&mut h);
                // Keep rendering until the last hit has faded out, then hold still.
                ((self.drive.pulse * 20.0) as u32).hash(&mut h);
                h.finish()
            });
            if key.is_some() && key == self.paused_key && !self.frame_out.is_empty() {
                return;
            }
            self.paused_key = key;
            // Look for baked-in black bars on the clean frame (effects add grain to them).
            if self.fill && self.ticks.is_multiple_of(CROP_EVERY) {
                self.bars.observe(&f.data, f.w, f.h);
            }
            let crop = self.bars.crop(f.w, f.h);
            let canvas = self.fill_canvas(area, f.w, f.h, crop);
            // With the backdrop on, effects only see the picture inside the bars, so a
            // shake or glitch never drags a black bar into view.
            let (x0, y0, x1, y1) = crop;
            let cropped =
                canvas.is_some() && crop != (0, 0, f.w, f.h) && f.data.len() >= f.w * f.h * 3;
            let (src, sw, sh) = if cropped {
                self.crop_buf.clear();
                for y in y0..y1 {
                    self.crop_buf
                        .extend_from_slice(&f.data[(y * f.w + x0) * 3..(y * f.w + x1) * 3]);
                }
                (&self.crop_buf[..], x1 - x0, y1 - y0)
            } else {
                (&f.data[..], f.w, f.h)
            };
            if self.bypass {
                self.fx_out.clear();
                self.fx_out
                    .extend_from_slice(&src[..(sw * sh * 3).min(src.len())]);
            } else {
                self.effects
                    .render(src, sw, sh, self.drive, dt, &mut self.fx_out);
            }
            effects::brighten(&mut self.fx_out, self.brightness);
            if let Some(why) = self.effects.gpu_failure() {
                self.status = Some((format!("effects run on the CPU: {why}"), false));
            }
            match canvas {
                Some((cw, ch)) => {
                    self.backdrop.compose(
                        &self.fx_out,
                        sw,
                        sh,
                        (0, 0, sw, sh),
                        cw,
                        ch,
                        &mut self.frame_out,
                    );
                    self.frame_dims = (cw, ch);
                }
                None => {
                    std::mem::swap(&mut self.fx_out, &mut self.frame_out);
                    self.frame_dims = (f.w, f.h);
                }
            }
            self.frame_gen += 1;
        }
    }

    /// Canvas size in pixels that covers the whole video area around a fw x fh frame,
    /// when the frame alone would leave empty space (and fill is on).
    /// The effects menu page on screen, if the menu is open.
    pub fn open_menu(&self) -> Option<FxPage> {
        self.fx_menu.then_some(self.fx_page)
    }

    fn show_delay(&mut self) {
        self.status = Some((format!("audio delay {} ms", self.audio_delay_ms), false));
    }

    /// Set the audio output delay (clamped to 0..=MAX_DELAY_MS).
    fn set_audio_delay(&mut self, ms: u32) {
        self.audio_delay_ms = ms.min(audio::MAX_DELAY_MS);
        let frames = u64::from(self.audio.rate) * u64::from(self.audio_delay_ms) / 1_000;
        self.audio.shared.set_delay_frames(frames);
    }

    /// Change the audio delay by `delta` ms and save it.
    fn nudge_audio_delay(&mut self, delta: i32) {
        let ms = (self.audio_delay_ms as i32 + delta).max(0) as u32;
        self.set_audio_delay(ms);
        self.save_settings();
    }

    /// Keys of the settings tab. Returns false for keys it leaves to the browser.
    fn settings_key(&mut self, k: KeyEvent) -> bool {
        let step = if k.modifiers.contains(KeyModifiers::SHIFT) {
            50
        } else {
            10
        };
        match k.code {
            KeyCode::Left | KeyCode::Char('-') => self.nudge_audio_delay(-step),
            KeyCode::Right | KeyCode::Char('+' | '=') => self.nudge_audio_delay(step),
            KeyCode::Char('0') => {
                self.set_audio_delay(0);
                self.save_settings();
            }
            KeyCode::Char('t') | KeyCode::Enter => {
                let shared = &self.audio.shared;
                shared.set_test(!shared.test_on());
            }
            _ => return false,
        }
        true
    }

    fn fill_canvas(
        &self,
        area: Rect,
        fw: usize,
        fh: usize,
        crop: effects::Crop,
    ) -> Option<(usize, usize)> {
        let video = ui::video_area(area, self.open_menu(), self.show_hud);
        if !self.fill || video.width == 0 || video.height == 0 {
            return None;
        }
        let (cw, ch) = match self.renderer {
            // One cell is one pixel wide and two tall.
            Renderer::Blocks => (video.width as usize, video.height as usize * 2),
            Renderer::Graphics => {
                // Area aspect in pixels; grow the frame to it in one direction.
                let aspect = video.width as f64 / (video.height as f64 * self.cell_aspect);
                if aspect > fw as f64 / fh as f64 {
                    ((fh as f64 * aspect) as usize, fh)
                } else {
                    (fw, (fw as f64 / aspect) as usize)
                }
            }
        };
        // Nothing worth filling, or the frame is from before a resize and doesn't fit.
        let picture = (crop.2 - crop.0) * (crop.3 - crop.1);
        let gain = (cw * ch) as f64 / picture as f64;
        (cw >= fw && ch >= fh && gain > 1.02).then_some((cw, ch))
    }

    fn apply_settings(&mut self, s: settings::Settings) {
        if let Some(i) = s
            .preset
            .and_then(|name| PRESETS.iter().position(|p| p.name == name))
        {
            self.set_preset(i);
        }
        if let Some(labels) = s.effects {
            let fxs: Vec<Fx> = labels.iter().filter_map(|l| Fx::from_label(l)).collect();
            self.effects.set_enabled(&fxs);
        }
        if let Some(i) = s.intensity.filter(|i| i.is_finite()) {
            self.effects.intensity = i.clamp(0.1, 2.0);
        }
        // --no-sync on the command line wins over the saved choice.
        self.sync = self.sync && s.sync.unwrap_or(true);
        self.fill = s.fill.unwrap_or(true);
        self.show_preview = s.preview.unwrap_or(true);
        self.set_audio_delay(s.audio_delay_ms.unwrap_or(0));
        self.brightness = s
            .brightness
            .unwrap_or(100)
            .clamp(BRIGHTNESS_MIN, BRIGHTNESS_MAX);
        for (hz, v) in s.freq_sensitivity.unwrap_or_default() {
            if hz % SLICE_HZ == 0 {
                self.analyzer
                    .set_slice_sensitivity((hz / SLICE_HZ) as usize, v);
            }
        }
    }

    fn save_settings(&mut self) {
        let s = settings::Settings {
            effects: Some(
                self.effects
                    .enabled()
                    .iter()
                    .map(|fx| fx.label().to_string())
                    .collect(),
            ),
            preset: Some(PRESETS[self.preset].name.to_string()),
            intensity: Some((self.effects.intensity * 10.0).round() / 10.0),
            sync: Some(self.sync),
            fill: Some(self.fill),
            preview: Some(self.show_preview),
            audio_delay_ms: Some(self.audio_delay_ms),
            brightness: Some(self.brightness),
            freq_sensitivity: Some(
                (0..SLICES)
                    .map(|i| (i, self.analyzer.slice_sensitivity(i)))
                    .filter(|&(i, v)| v != analysis::default_slice_sensitivity(i))
                    .map(|(i, v)| (analysis::slice_hz(i), (v * 10.0).round() / 10.0))
                    .collect(),
            ),
        };
        if let Err(e) = settings::save(&s) {
            self.status = Some((format!("couldn't save settings: {e:#}"), true));
        }
    }

    /// Pixel size the video decoder should produce for the current renderer.
    fn decode_size(&self, area: Rect, aspect: f64) -> (usize, usize) {
        match self.renderer {
            Renderer::Blocks => ui::fit(
                ui::video_area(area, self.open_menu(), self.show_hud),
                aspect,
                self.cfg.max_width,
            ),
            Renderer::Graphics => {
                let h = RES_STEPS[self.res];
                (((h as f64 * aspect) as usize).max(2) & !1, h)
            }
        }
    }

    fn step_res(&mut self, up: bool) {
        if self.renderer == Renderer::Blocks {
            self.status = Some((
                "blocks renderer: resolution follows the terminal size (shrink the font for more)"
                    .into(),
                false,
            ));
            return;
        }
        self.res = if up {
            (self.res + 1).min(RES_STEPS.len() - 1)
        } else {
            self.res.saturating_sub(1)
        };
        self.resize_at = Some(Instant::now()); // apply on the next tick, no debounce
    }

    fn toggle_renderer(&mut self) {
        if self.graphics.is_none() {
            self.status = Some((
                "this terminal shows no pixel graphics (neither the kitty protocol nor sixel)"
                    .into(),
                false,
            ));
            return;
        }
        self.renderer = match self.renderer {
            Renderer::Graphics => Renderer::Blocks,
            Renderer::Blocks => Renderer::Graphics,
        };
        self.resize_at = Some(Instant::now());
    }

    pub fn graphics_name(&self) -> &'static str {
        self.graphics.as_ref().map_or("", Graphics::name)
    }

    /// Sync off: effects sit at a steady base level with random hits now and then.
    fn free_drive(&mut self, dt: f32) -> Drive {
        let beat = self.rng.f32() < dt * 0.7;
        let strength = if beat { self.rng.f32() } else { 0.0 };
        self.free_pulse = if beat {
            0.6 + 0.4 * strength
        } else {
            (self.free_pulse * (-dt * 5.0).exp()).max(0.3)
        };
        Drive {
            pulse: self.free_pulse,
            level: 0.4,
            beat,
            strength,
        }
    }

    // ---- keys ----

    fn on_key(&mut self, k: KeyEvent) {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.show_help {
            self.show_help = false;
            return;
        }
        if self.account_ui.is_some() {
            self.account_key(k);
        } else if self.video_menu.is_some() {
            self.video_menu_key(k);
        } else if self.show_video {
            self.player_key(k);
        } else {
            self.browse_key(k);
        }
    }

    fn browse_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if matches!(self.focus, Focus::Search) {
            match k.code {
                KeyCode::Enter => self.submit_query(),
                KeyCode::Char('t') if ctrl => self.search_kind = self.search_kind.next(),
                KeyCode::Esc | KeyCode::Tab | KeyCode::Down => self.focus = Focus::Results,
                _ => {
                    self.query.handle(k);
                }
            }
            return;
        }

        if self.tab == Tab::Settings && self.settings_key(k) {
            return;
        }
        let len = if self.tab == Tab::Queue {
            self.queue.items.len()
        } else {
            self.view().entries.len()
        };
        let (cols, rows) = (self.grid.0.max(1), self.grid.1.max(1));
        let state = if self.tab == Tab::Queue {
            &mut self.queue_state
        } else {
            &mut self.view_mut().state
        };
        let sel = state.selected().unwrap_or(0);
        let last = len.saturating_sub(1);
        let page = cols * rows;
        let mut select = |i: usize| state.select((len > 0).then_some(i.min(last)));
        let col = sel % cols;
        match k.code {
            KeyCode::Up | KeyCode::Char('k') if sel >= cols => return select(sel - cols),
            KeyCode::Up | KeyCode::Char('k') => return select(sel),
            // On the last row the move ends on the last card.
            KeyCode::Down | KeyCode::Char('j') if sel / cols < last / cols => {
                return select(sel + cols);
            }
            KeyCode::Down | KeyCode::Char('j') => return select(sel),
            KeyCode::Right | KeyCode::Char('l') if col + 1 < cols => return select(sel + 1),
            // At the left edge, left still backs out of a playlist or channel (below).
            KeyCode::Left | KeyCode::Char('h') if col > 0 => return select(sel - 1),
            KeyCode::PageUp => return select(sel.saturating_sub(page)),
            KeyCode::PageDown => return select(sel + page),
            KeyCode::Home | KeyCode::Char('g') => return select(0),
            KeyCode::End | KeyCode::Char('G') => return select(last),
            _ => {}
        }

        let depth = self.tabs[self.tab as usize].len();
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc | KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') if depth > 1 => {
                self.tabs[self.tab as usize].pop();
            }
            KeyCode::Esc => self.quit = true,
            KeyCode::Char('/') | KeyCode::Char('i') => {
                self.tab = Tab::Search;
                self.focus = Focus::Search;
            }
            KeyCode::Char(c @ '1'..='7') => self.switch_tab(Tab::ALL[c as usize - '1' as usize]),
            KeyCode::Tab => self.switch_tab(Tab::ALL[(self.tab as usize + 1) % Tab::ALL.len()]),
            KeyCode::BackTab => {
                self.switch_tab(Tab::ALL[(self.tab as usize + Tab::ALL.len() - 1) % Tab::ALL.len()])
            }
            KeyCode::Char('t') if self.tab == Tab::Search => {
                self.search_kind = self.search_kind.next();
                self.submit_query();
            }
            KeyCode::Enter => self.activate(),
            KeyCode::Char('r') => {
                if let Some(e) = self.selected_entry() {
                    self.start_radio(e, true);
                }
            }
            KeyCode::Char('R') => self.random_radio(),
            KeyCode::Char('c') => self.open_channel(),
            KeyCode::Char('S') => self.shuffle_play(),
            KeyCode::Char('a') => self.enqueue(),
            KeyCode::Char('o') => self.open_video_menu(),
            KeyCode::Char('y') => match self.selected_entry() {
                Some(e) => self.copy_link(e.url()),
                None => self.status = Some(("nothing selected to copy".into(), false)),
            },
            KeyCode::Char('x') | KeyCode::Delete if self.tab == Tab::Queue => {
                if let Some(i) = self.queue_state.selected()
                    && !self.queue.remove(i, self.active)
                {
                    self.status = Some(("can't remove the playing video".into(), false));
                }
            }
            KeyCode::Char('x') | KeyCode::Delete if self.tab == Tab::History && depth == 1 => {
                if let Some((_, e)) = self.view().selected() {
                    let id = e.target.clone();
                    self.history.remove(&id);
                    if let Err(e) = self.history.save() {
                        self.status = Some((format!("couldn't save history: {e:#}"), true));
                    }
                    self.sync_history();
                }
            }
            KeyCode::Char('u') => {
                if matches!(self.tab, Tab::Library | Tab::History) && depth == 1 {
                    return;
                }
                self.view_mut().loaded = false;
                self.load_view();
            }
            KeyCode::Char('L') => {
                self.account_ui = Some(AccountUi::Menu);
                self.account_msg = None;
            }
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Char('p') => {
                self.show_preview = !self.show_preview;
                self.save_settings();
            }
            // Playback continues while browsing.
            KeyCode::Char('v') if self.active => self.show_video = true,
            KeyCode::Char(' ') if self.player.is_some() => {
                if let Some(p) = &self.player {
                    p.toggle_pause()
                }
            }
            KeyCode::Char('n') => self.skip(true),
            KeyCode::Char('N') => self.skip(false),
            _ => {}
        }
    }

    fn selected_entry(&self) -> Option<Entry> {
        if self.tab == Tab::Queue {
            let i = self.queue_state.selected()?;
            return self.queue.items.get(i).cloned();
        }
        self.view().selected().map(|(_, e)| e.clone())
    }

    fn activate(&mut self) {
        if self.tab == Tab::Queue {
            if let Some(i) = self.queue_state.selected()
                && self.queue.jump(i).is_some()
            {
                self.begin_playback();
                self.play_current();
            }
            return;
        }
        // Search results and history play one at a time.
        let single = matches!(self.tab, Tab::Search | Tab::History)
            && self.tabs[self.tab as usize].len() == 1;
        let Some((i, entry)) = self.view().selected() else {
            return;
        };
        let entry = entry.clone();
        match entry.kind {
            // Feeds and playlists play through.
            Kind::Video if single => self.play_single(entry),
            Kind::Video => {
                let entries = self.view().entries.clone();
                self.play_entries(&entries, i);
            }
            _ => self.push_view(entry.title.clone(), entry.list_target()),
        }
    }

    /// Open the channel of the playing video's uploader (in the player) or of the selected
    /// video's (or the selected channel).
    fn open_channel(&mut self) {
        if self.show_video {
            return self.open_playing_channel();
        }
        let Some(e) = self.selected_entry() else {
            return;
        };
        if e.kind == Kind::Playlist {
            self.status = Some(("select a video to see its channel".into(), false));
            return;
        }
        let url = match e.kind {
            Kind::Channel => Some(e.target.clone()),
            _ => e
                .meta
                .channel_url
                .clone()
                .or_else(|| match self.details.get(&e.target) {
                    Some(preview::Slot::Ready(d)) => d.channel_url.clone(),
                    _ => None,
                }),
        };
        let Some(url) = url else {
            let msg = match self.details.get(&e.target) {
                Some(preview::Slot::Failed) => "couldn't find this video's channel",
                _ => "still looking up the channel: try again in a moment",
            };
            // Ask for the details even if the pane and the card are off screen.
            self.detail_wants.push(e.target.clone());
            self.status = Some((msg.into(), false));
            return;
        };
        let name = if e.kind == Kind::Channel || e.channel.is_empty() {
            e.title.clone()
        } else {
            e.channel.clone()
        };
        self.show_channel(name, url);
    }

    /// Leave the player for the playing video's channel; the video plays on (`v` goes
    /// back to it).
    fn open_playing_channel(&mut self) {
        let Some(p) = &self.player else {
            let msg = "still loading the video: try again in a moment";
            return self.status = Some((msg.into(), false));
        };
        let Some(url) = p.channel_url.clone() else {
            let msg = "couldn't find this video's channel";
            return self.status = Some((msg.into(), false));
        };
        let name = match p.channel.is_empty() {
            true => "channel".to_string(),
            false => p.channel.clone(),
        };
        self.show_video = false;
        self.show_channel(name, url);
    }

    /// List a channel's uploads on top of the current tab's lists.
    fn show_channel(&mut self, name: String, url: String) {
        let channel = Entry {
            kind: Kind::Channel,
            target: url,
            title: name,
            channel: String::new(),
            duration: None,
            views: None,
            meta: Default::default(),
        };
        if matches!(self.tab, Tab::Queue | Tab::Settings) {
            // These have no list stack: open it from search instead.
            self.tab = Tab::Search;
        }
        self.focus = Focus::Results;
        self.status = None;
        let target = channel.list_target();
        // Asking again from the channel's own list changes nothing.
        if self.view().target.as_deref() != Some(target.as_str()) {
            self.push_view(channel.title, target);
        }
    }

    fn videos_here(&self) -> Vec<Entry> {
        let entries = if self.tab == Tab::Queue {
            &self.queue.items
        } else {
            &self.view().entries
        };
        entries
            .iter()
            .filter(|e| e.kind == Kind::Video)
            .cloned()
            .collect()
    }

    /// Radio seeded from a random video of the current list.
    fn random_radio(&mut self) {
        let videos = self.videos_here();
        if videos.is_empty() {
            self.status = Some(("no videos in this list to start a radio from".into(), false));
            return;
        }
        let seed = videos[self.rng.below(videos.len())].clone();
        self.start_radio(seed, true);
    }

    fn shuffle_play(&mut self) {
        let videos = self.videos_here();
        if videos.is_empty() {
            return;
        }
        self.queue.set(&videos, 0);
        self.queue.shuffle_all(&mut self.rng);
        self.begin_playback();
        self.play_current();
    }

    fn enqueue(&mut self) {
        match self.selected_entry() {
            Some(e) if e.kind == Kind::Video && self.tab != Tab::Queue => {
                let title = e.title.clone();
                self.queue.push(e);
                self.status = Some((
                    format!("queued {title} ({} in queue)", self.queue.items.len()),
                    false,
                ));
            }
            Some(e) if e.kind != Kind::Video => {
                self.status = Some(("open it (enter) to play or queue its videos".into(), false))
            }
            _ => {}
        }
    }

    // ---- video menu: like, dislike, playlists ----

    /// Open the menu for the playing video (in the player) or the selected one.
    fn open_video_menu(&mut self) {
        let video = if self.show_video {
            let title = self.player.as_ref().map(|p| p.title.clone());
            self.player_video.clone().zip(title)
        } else {
            self.selected_entry()
                .filter(|e| e.kind == Kind::Video)
                .map(|e| (e.target, e.title))
        };
        let Some((id, title)) = video.filter(|v| youtube::is_video_id(&v.0)) else {
            let msg = "liking and saving to playlists need a YouTube video";
            return self.status = Some((msg.into(), false));
        };
        if self.signed_in.is_none() {
            let msg = "sign in (L in the browser) to like videos and save them to playlists";
            return self.status = Some((msg.into(), false));
        }
        self.video_menu = Some(VideoMenu {
            id,
            title,
            page: MenuPage::Actions(0),
            msg: None,
        });
    }

    fn video_menu_key(&mut self, k: KeyEvent) {
        let Some(menu) = self.video_menu.as_mut() else {
            return;
        };
        let up = matches!(k.code, KeyCode::Up | KeyCode::Char('k'));
        let down = matches!(k.code, KeyCode::Down | KeyCode::Char('j'));
        match &mut menu.page {
            MenuPage::Actions(sel) => {
                let last = VIDEO_ACTIONS.len() - 1;
                let picked = match k.code {
                    KeyCode::Esc | KeyCode::Char('q' | 'o') => return self.video_menu = None,
                    _ if up => return *sel = sel.saturating_sub(1),
                    _ if down => return *sel = (*sel + 1).min(last),
                    KeyCode::Home => return *sel = 0,
                    KeyCode::End => return *sel = last,
                    KeyCode::Enter | KeyCode::Char(' ') => VIDEO_ACTIONS[*sel].0,
                    KeyCode::Char(c) if VIDEO_ACTIONS.iter().any(|a| a.0 == c) => c,
                    _ => return,
                };
                match picked {
                    'l' => self.rate(innertube::Rating::Like),
                    'd' => self.rate(innertube::Rating::Dislike),
                    'r' => self.rate(innertube::Rating::None),
                    _ => self.load_playlists(),
                }
            }
            MenuPage::Playlists { list, sel, .. } => {
                let last = list.as_ref().map_or(0, |l| l.len().saturating_sub(1));
                match k.code {
                    KeyCode::Char('q' | 'o') => self.video_menu = None,
                    KeyCode::Esc | KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => {
                        menu.page = MenuPage::Actions(VIDEO_ACTIONS.len() - 1);
                        menu.msg = None;
                    }
                    _ if up => *sel = sel.saturating_sub(1),
                    _ if down => *sel = (*sel + 1).min(last),
                    KeyCode::Home | KeyCode::Char('g') => *sel = 0,
                    KeyCode::End | KeyCode::Char('G') => *sel = last,
                    KeyCode::Enter | KeyCode::Char(' ') => self.toggle_playlist(),
                    KeyCode::Char('u') => self.load_playlists(),
                    _ => {}
                }
            }
        }
    }

    /// Like or dislike the menu's video (or take that back), in the background.
    fn rate(&mut self, rating: innertube::Rating) {
        let Some(menu) = self.video_menu.take() else {
            return;
        };
        let title: String = menu.title.chars().take(60).collect();
        self.status = Some(("telling YouTube…".into(), false));
        self.spawn(
            move || {
                innertube::rate(&menu.id, rating)
                    .map(|()| format!("{} {title}", rating.done()))
                    .with_context(|| format!("couldn't {} {title}", rating.verb()))
            },
            |_, result| Msg::Rated(result),
        );
    }

    /// Ask YouTube for the account's playlists and which of them hold the menu's video.
    fn load_playlists(&mut self) {
        let Some(id) = self.video_menu.as_ref().map(|m| m.id.clone()) else {
            return;
        };
        let token = self.spawn(move || innertube::playlists(&id), Msg::Playlists);
        if let Some(menu) = self.video_menu.as_mut() {
            menu.msg = None;
            menu.page = MenuPage::Playlists {
                list: None,
                sel: 0,
                pending: Some((token, None)),
            };
        }
    }

    fn on_playlists(&mut self, token: u64, result: Result<Vec<innertube::Playlist>>) {
        let Some(menu) = self.video_menu.as_mut() else {
            return;
        };
        let MenuPage::Playlists { list, pending, .. } = &mut menu.page else {
            return;
        };
        if *pending != Some((token, None)) {
            return;
        }
        *pending = None;
        match result {
            Ok(found) => *list = Some(found),
            Err(e) => menu.msg = Some((format!("{e:#}"), true)),
        }
    }

    /// Put the menu's video in the selected playlist, or take it out of there.
    fn toggle_playlist(&mut self) {
        let Some(menu) = self.video_menu.as_ref() else {
            return;
        };
        let MenuPage::Playlists {
            list: Some(list),
            sel,
            pending: None,
        } = &menu.page
        else {
            return;
        };
        let (Some(playlist), row) = (list.get(*sel).cloned(), *sel) else {
            return;
        };
        let (video, add) = (menu.id.clone(), !playlist.contains);
        let token = self.spawn(
            move || {
                let name = &playlist.title;
                innertube::set_in_playlist(&playlist.id, &video, add)
                    .map(|()| match add {
                        true => format!("saved to {name}"),
                        false => format!("removed from {name}"),
                    })
                    .with_context(|| match add {
                        true => format!("couldn't save to {name}"),
                        false => format!("couldn't remove from {name}"),
                    })
            },
            Msg::PlaylistEdited,
        );
        if let Some(VideoMenu {
            page: MenuPage::Playlists { pending, .. },
            msg,
            ..
        }) = self.video_menu.as_mut()
        {
            *pending = Some((token, Some(row)));
            *msg = None;
        }
    }

    fn on_playlist_edited(&mut self, token: u64, result: Result<String>) {
        let said = match result {
            Ok(msg) => (msg, false),
            Err(e) => (format!("{e:#}"), true),
        };
        // The menu that asked for it shows the answer; when it's gone, the footer does.
        if let Some(menu) = self.video_menu.as_mut()
            && let MenuPage::Playlists { list, pending, .. } = &mut menu.page
            && let Some((_, Some(row))) = pending.take_if(|p| p.0 == token)
        {
            if !said.1
                && let Some(p) = list.as_mut().and_then(|l| l.get_mut(row))
            {
                p.contains = !p.contains;
            }
            menu.msg = Some(said);
        } else {
            self.announce(said.0, said.1);
        }
    }

    /// Turn every effect off, or back on as they were picked.
    fn toggle_bypass(&mut self) {
        self.bypass = !self.bypass;
        // Trails and held frames from before would jump in when the effects return.
        self.effects.reset();
        let msg = if self.bypass {
            "effects off"
        } else {
            "effects on"
        };
        self.status = Some((msg.into(), false));
    }

    /// Play the video over and over, or not.
    fn toggle_loop(&mut self) {
        self.looping = !self.looping;
        if let Some(p) = &self.player {
            p.set_looping(self.looping);
        }
        let msg = if self.looping {
            "loop on: the video plays over and over"
        } else {
            "loop off"
        };
        self.status = Some((msg.into(), false));
    }

    /// Save the playing video (or just its audio) to the downloads folder, in the
    /// background.
    fn download(&mut self, what: download::What) {
        let Some(p) = &self.player else {
            return;
        };
        let noun = what.noun();
        if p.duration.is_none() {
            return self.announce("a live stream can't be saved".into(), true);
        }
        let page = p.page.clone();
        if self
            .downloads
            .iter()
            .any(|d| d.page == page && d.what == what)
        {
            return self.announce(format!("already saving this {noun}"), false);
        }
        let job = download::Job::default();
        let token = self.spawn(
            {
                let (page, job) = (page.clone(), job.clone());
                move || download::run(&page, what, &job)
            },
            Msg::Downloaded,
        );
        self.downloads.push(Saving {
            token,
            page,
            what,
            job,
        });
        let dir = download::dir().map_or_else(|_| "~/Downloads".into(), |d| download::show(&d));
        self.announce(format!("saving the {noun} to {dir}"), false);
    }

    /// Copy a link (to a video, playlist or channel) to the clipboard.
    fn copy_link(&mut self, url: String) {
        match clipboard::copy(&url) {
            Ok(_) => self.announce(format!("copied {url}"), false),
            Err(e) => self.announce(format!("couldn't copy the link: {e}"), true),
        }
    }

    fn on_downloaded(&mut self, token: u64, result: Result<std::path::PathBuf>) {
        self.downloads.retain(|d| d.token != token);
        match result {
            Ok(file) => self.announce(format!("saved {}", download::show(&file)), false),
            Err(e) => self.announce(format!("download failed: {e:#}"), true),
        }
    }

    /// Stop the downloads that are still running (on quit).
    fn cancel_downloads(&mut self) {
        for d in self.downloads.drain(..) {
            d.job.cancel();
        }
    }

    /// How far the download of the playing video (or of its audio) is, in percent.
    pub fn download_percent(&self, what: download::What) -> Option<u32> {
        let page = &self.player.as_ref()?.page;
        self.downloads
            .iter()
            .find(|d| &d.page == page && d.what == what)
            .map(|d| d.job.percent())
    }

    /// Tell the user about a download or a copied link: in the footer, and for a while in the HUD.
    fn announce(&mut self, msg: String, error: bool) {
        self.status = Some((msg.clone(), error));
        self.notice = Some((msg, error, Instant::now()));
    }

    /// What a download said a moment ago (message, is_error).
    pub fn notice(&self) -> Option<(&str, bool)> {
        self.notice
            .as_ref()
            .filter(|n| n.2.elapsed() < NOTICE_FOR)
            .map(|n| (n.0.as_str(), n.1))
    }

    /// Make the picture brighter (`up`) or darker by one step, and save it.
    fn step_brightness(&mut self, up: bool) {
        self.brightness = if up {
            self.brightness + BRIGHTNESS_STEP
        } else {
            self.brightness.saturating_sub(BRIGHTNESS_STEP)
        }
        .clamp(BRIGHTNESS_MIN, BRIGHTNESS_MAX);
        self.status = Some((format!("brightness {}%", self.brightness), false));
        self.save_settings();
    }

    /// Keys for the open effects menu. Returns false for keys it leaves to the player.
    fn fx_menu_key(&mut self, k: KeyEvent) -> bool {
        match k.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.fx_page = match self.fx_page {
                    FxPage::Effects => FxPage::Freq,
                    FxPage::Freq => FxPage::Effects,
                };
                return true;
            }
            // Esc first drops a selection of slices.
            KeyCode::Esc if self.fx_page == FxPage::Freq && self.freq_anchor.is_some() => {
                self.freq_anchor = None;
                return true;
            }
            KeyCode::Esc | KeyCode::Char('e') => {
                self.fx_menu = false;
                return true;
            }
            _ => {}
        }
        match self.fx_page {
            FxPage::Effects => self.effects_page_key(k),
            FxPage::Freq => self.freq_page_key(k),
        }
    }

    fn effects_page_key(&mut self, k: KeyEvent) -> bool {
        let n = Fx::ALL.len();
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.fx_cursor = (self.fx_cursor + n - 1) % n,
            KeyCode::Down | KeyCode::Char('j') => self.fx_cursor = (self.fx_cursor + 1) % n,
            KeyCode::PageUp => self.fx_cursor = self.fx_cursor.saturating_sub(8),
            KeyCode::PageDown => self.fx_cursor = (self.fx_cursor + 8).min(n - 1),
            KeyCode::Home => self.fx_cursor = 0,
            KeyCode::End => self.fx_cursor = n - 1,
            KeyCode::Char(' ') | KeyCode::Enter => self.toggle_fx(self.fx_cursor),
            KeyCode::Char('c') => {
                self.effects.set_enabled(&[]);
                self.save_settings();
            }
            _ => return false,
        }
        true
    }

    /// The selected slices: from `freq_anchor` to `freq_cursor`, or just the cursor.
    /// While several slices are selected on the frequency page, only their
    /// frequencies are heard: (lowest, highest) Hz.
    pub fn solo(&self) -> Option<(u32, u32)> {
        let sel = self.freq_selection();
        let on_page = self.show_video && self.open_menu() == Some(FxPage::Freq);
        (on_page && sel.end() > sel.start()).then(|| {
            let hz = analysis::slice_hz;
            (hz(*sel.start()), hz(*sel.end()) + SLICE_HZ)
        })
    }

    pub fn freq_selection(&self) -> RangeInclusive<usize> {
        let cursor = self.freq_cursor.min(SLICES - 1);
        let anchor = self.freq_anchor.unwrap_or(cursor).min(SLICES - 1);
        anchor.min(cursor)..=anchor.max(cursor)
    }

    /// The frequency panel: left / right pick a slice (with option, 10 at a time; with
    /// shift, grow a selection), up / down move every selected slice.
    fn freq_page_key(&mut self, k: KeyEvent) -> bool {
        let last = SLICES - 1;
        let i = self.freq_cursor.min(last);
        // Option (or ctrl) + arrow jumps 10 slices. Many macOS terminals send option +
        // arrow as esc b / esc f.
        let alt = k
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
        let step = if alt { 10 } else { 1 };
        let to = match k.code {
            KeyCode::Left => Some(i.saturating_sub(step)),
            KeyCode::Right => Some((i + step).min(last)),
            KeyCode::Char('b') if alt => Some(i.saturating_sub(10)),
            KeyCode::Char('f') if alt => Some((i + 10).min(last)),
            KeyCode::PageUp => Some(i.saturating_sub(20)),
            KeyCode::PageDown => Some((i + 20).min(last)),
            KeyCode::Home => Some(0),
            KeyCode::End => Some(last),
            _ => None,
        };
        if let Some(to) = to {
            if k.modifiers.contains(KeyModifiers::SHIFT) {
                self.freq_anchor.get_or_insert(i);
            } else {
                self.freq_anchor = None;
            }
            self.freq_cursor = to;
            return true;
        }
        let sel = self.freq_selection();
        let changed = match k.code {
            KeyCode::Up | KeyCode::Char('+' | '=') => self.analyzer.nudge_slices(sel, 1.0),
            KeyCode::Down | KeyCode::Char('-') => self.analyzer.nudge_slices(sel, -1.0),
            KeyCode::Char('0') => self.analyzer.set_slices(sel, |_| 0.0),
            KeyCode::Char(' ') | KeyCode::Enter => self
                .analyzer
                .set_slices(sel, analysis::default_slice_sensitivity),
            KeyCode::Char('c') => {
                self.analyzer.reset_sensitivity();
                true
            }
            KeyCode::Char('a') => {
                // Select the cursor's band; again drops the selection.
                let band = ui::band_of(i).slices();
                let whole = band.start..=band.end - 1;
                if sel == whole {
                    self.freq_anchor = None;
                } else {
                    self.freq_anchor = Some(*whole.start());
                    self.freq_cursor = *whole.end();
                }
                false
            }
            _ => return false,
        };
        if changed {
            self.save_settings();
        }
        true
    }

    fn toggle_fx(&mut self, i: usize) {
        if let Some(&fx) = Fx::ALL.get(i) {
            self.fx_cursor = i;
            self.effects.toggle(fx);
            self.save_settings();
        }
    }

    /// Pasted text (bracketed paste) goes into the text field on screen; in the
    /// browser it goes to the search, so a pasted YouTube link is one enter away.
    fn on_paste(&mut self, text: &str) {
        if self.show_help {
            return;
        }
        match &mut self.account_ui {
            Some(AccountUi::Path(path)) => path.insert(text),
            Some(_) => {}
            None if self.show_video || self.video_menu.is_some() => {}
            None => {
                self.tab = Tab::Search;
                self.focus = Focus::Search;
                self.query.insert(text);
            }
        }
    }

    fn on_mouse(&mut self, m: MouseEvent) {
        let pos = Position::new(m.column, m.row);
        if self.show_help {
            if matches!(m.kind, MouseEventKind::Down(_)) {
                self.show_help = false;
            }
            return;
        }
        if self.video_menu.is_some() && self.account_ui.is_none() {
            return;
        }
        if !self.show_video
            && self.account_ui.is_none()
            && self.preview_text.is_some_and(|r| r.contains(pos))
        {
            match m.kind {
                MouseEventKind::ScrollUp => {
                    self.preview_scroll = self.preview_scroll.saturating_sub(PREVIEW_SCROLL);
                    return;
                }
                // ui::draw clamps it to the text's length.
                MouseEventKind::ScrollDown => {
                    self.preview_scroll = self.preview_scroll.saturating_add(PREVIEW_SCROLL);
                    return;
                }
                _ => {}
            }
        }
        // In the preview pane, or in the player's HUD.
        if self.account_ui.is_none()
            && m.kind == MouseEventKind::Down(MouseButton::Left)
            && self.channel_button.is_some_and(|r| r.contains(pos))
        {
            self.focus = Focus::Results;
            return self.open_channel();
        }
        if !self.show_video
            && self.account_ui.is_none()
            && m.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some(r) = self.search_rect
        {
            if r.contains(pos) {
                self.focus = Focus::Search;
                self.query.click(usize::from(pos.x - r.x));
            } else if matches!(self.focus, Focus::Search) {
                self.focus = Focus::Results;
            }
            return;
        }
        if !self.show_video || self.account_ui.is_some() {
            return;
        }
        let in_menu = self.fx_menu_rect.is_some_and(|r| r.contains(pos));
        if matches!(m.kind, MouseEventKind::Up(_)) {
            // A click without a drag selects just that slice.
            if self.freq_drag == Some(FreqDrag::Select)
                && self.freq_anchor == Some(self.freq_cursor)
            {
                self.freq_anchor = None;
            }
            self.freq_drag = None;
        }
        if m.kind == MouseEventKind::Down(MouseButton::Left) {
            if self.fx_button.is_some_and(|r| r.contains(pos)) {
                self.fx_menu = !self.fx_menu;
                return;
            }
            if self.bypass_button.is_some_and(|r| r.contains(pos)) {
                return self.toggle_bypass();
            }
            if self.loop_button.is_some_and(|r| r.contains(pos)) {
                return self.toggle_loop();
            }
            if self.save_video_button.is_some_and(|r| r.contains(pos)) {
                return self.download(download::What::Video);
            }
            if self.save_audio_button.is_some_and(|r| r.contains(pos)) {
                return self.download(download::What::Audio);
            }
            if self.dimmer_button.is_some_and(|r| r.contains(pos)) {
                return self.step_brightness(false);
            }
            if self.brighter_button.is_some_and(|r| r.contains(pos)) {
                return self.step_brightness(true);
            }
            if let Some(&(_, page)) = self.fx_tabs.iter().find(|t| t.0.contains(pos)) {
                self.fx_page = page;
                return;
            }
        }
        if !in_menu {
            return;
        }
        match self.fx_page {
            FxPage::Effects => match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(i) = ui::fx_row_at(self, pos) {
                        self.toggle_fx(i);
                    }
                }
                MouseEventKind::ScrollUp => self.fx_cursor = self.fx_cursor.saturating_sub(1),
                MouseEventKind::ScrollDown => {
                    self.fx_cursor = (self.fx_cursor + 1).min(Fx::ALL.len() - 1)
                }
                _ => {}
            },
            FxPage::Freq => self.freq_mouse(m.kind, pos),
        }
    }

    /// In the level columns, click to pick a slice and drag to select a range. In the
    /// sensitivity strip, click a row to set the slice (or the whole selection, when
    /// the click is inside it) to that value, and drag to set every column on the way,
    /// like drawing a curve.
    fn freq_mouse(&mut self, kind: MouseEventKind, pos: Position) {
        let Some(geom) = self.freq_geom else { return };
        let last = SLICES - 1;
        let down = matches!(kind, MouseEventKind::Down(MouseButton::Left));
        match kind {
            MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left) => {
                let Some(i) = geom.slice_at(pos.x) else {
                    return;
                };
                let in_levels = (geom.levels.y..=geom.levels.bottom()).contains(&pos.y);
                let value = geom.sens_at(pos.y);
                match (down, self.freq_drag, value) {
                    // Start or grow a selection.
                    (true, _, None) if in_levels => {
                        self.freq_cursor = i;
                        self.freq_anchor = Some(i);
                        self.freq_drag = Some(FreqDrag::Select);
                    }
                    (false, Some(FreqDrag::Select), _) => self.freq_cursor = i,
                    // A click inside a selection sets all of it.
                    (true, _, Some(v))
                        if self.freq_anchor.is_some() && self.freq_selection().contains(&i) =>
                    {
                        if self.analyzer.set_slices(self.freq_selection(), |_| v) {
                            self.save_settings();
                        }
                        self.freq_drag = None;
                    }
                    (_, drag, Some(v)) => {
                        let from = match drag {
                            Some(FreqDrag::Paint(j, w)) if !down => (j, w),
                            _ => (i, v),
                        };
                        self.freq_cursor = i;
                        self.freq_anchor = None;
                        self.freq_drag = Some(FreqDrag::Paint(i, v));
                        let span = i as f32 - from.0 as f32;
                        let lo = from.0.min(i);
                        let changed = self.analyzer.set_slices(lo..=from.0.max(i), |j| {
                            let t = if span == 0.0 {
                                1.0
                            } else {
                                (j as f32 - from.0 as f32) / span
                            };
                            from.1 + (v - from.1) * t
                        });
                        if changed {
                            self.save_settings();
                        }
                    }
                    _ => {}
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollLeft => {
                self.freq_anchor = None;
                self.freq_cursor = self.freq_cursor.saturating_sub(2)
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollRight => {
                self.freq_anchor = None;
                self.freq_cursor = (self.freq_cursor + 2).min(last)
            }
            _ => {}
        }
    }

    fn player_key(&mut self, k: KeyEvent) {
        if self.fx_menu && self.fx_menu_key(k) {
            return;
        }
        match k.code {
            KeyCode::Char('e') => {
                self.fx_menu = true;
                return;
            }
            KeyCode::Char('x') => return self.toggle_bypass(),
            KeyCode::Char('l') => return self.toggle_loop(),
            KeyCode::Char('d') => return self.download(download::What::Video),
            KeyCode::Char('D') => return self.download(download::What::Audio),
            KeyCode::Char('o') => return self.open_video_menu(),
            KeyCode::Char('c') => return self.open_channel(),
            KeyCode::Char('y') => {
                if let Some(page) = self.player.as_ref().map(|p| p.page.clone()) {
                    self.copy_link(page);
                }
                return;
            }
            KeyCode::Char('-') => return self.step_brightness(false),
            KeyCode::Char('=' | '+') => return self.step_brightness(true),
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Backspace => {
                return self.stop_playback(None);
            }
            KeyCode::Char('b') | KeyCode::Tab => {
                self.show_video = false;
                return;
            }
            KeyCode::Char('n') | KeyCode::Char('>') => return self.skip(true),
            KeyCode::Char('N') | KeyCode::Char('<') => return self.skip(false),
            KeyCode::Char('m') => {
                match self.queue.current().cloned() {
                    Some(e) if self.player.is_some() => self.start_radio(e, false),
                    _ => self.status = Some(("radio needs a playing YouTube video".into(), false)),
                }
                return;
            }
            KeyCode::Char('z') => {
                self.queue.shuffle_rest(&mut self.rng);
                self.status = Some(("shuffled the rest of the queue".into(), false));
                return;
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                return;
            }
            KeyCode::Up => {
                return self
                    .audio
                    .shared
                    .set_volume(self.audio.shared.volume() + 0.1);
            }
            KeyCode::Down => {
                return self
                    .audio
                    .shared
                    .set_volume(self.audio.shared.volume() - 0.1);
            }
            KeyCode::Char('s') => self.sync = !self.sync,
            KeyCode::Char('f') => self.fill = !self.fill,
            KeyCode::Char('p') => self.set_preset((self.preset + 1) % PRESETS.len()),
            KeyCode::Char('P') => {
                self.set_preset((self.preset + PRESETS.len() - 1) % PRESETS.len())
            }
            KeyCode::Char('[') => self.effects.intensity = (self.effects.intensity - 0.1).max(0.1),
            KeyCode::Char(']') => self.effects.intensity = (self.effects.intensity + 0.1).min(2.0),
            KeyCode::Char('h') => return self.show_hud = !self.show_hud,
            KeyCode::Char('r') => return self.step_res(true),
            KeyCode::Char('R') => return self.step_res(false),
            KeyCode::Char('g') => return self.toggle_renderer(),
            KeyCode::Char(',') => {
                self.nudge_audio_delay(-10);
                return self.show_delay();
            }
            KeyCode::Char('.') => {
                self.nudge_audio_delay(10);
                return self.show_delay();
            }
            _ => {}
        }
        if matches!(k.code, KeyCode::Char('s' | 'f' | 'p' | 'P' | '[' | ']')) {
            return self.save_settings();
        }

        let Some(p) = self.player.as_mut() else {
            return;
        };
        let seek = |p: &mut Player, d: f64| p.seek(d).err().map(|e| (format!("{e:#}"), true));
        match k.code {
            KeyCode::Char(' ') => p.toggle_pause(),
            KeyCode::Char('0') => self.status = seek(p, -p.position()),
            KeyCode::Left => self.status = seek(p, -SEEK_STEP),
            KeyCode::Right => self.status = seek(p, SEEK_STEP),
            _ => {}
        }
    }

    /// Changes when what's on screen moves around: another screen, tab, list, scroll
    /// position, overlay or video. Not on things that tick, like the clock or spinner.
    fn layout_signature(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut h = DefaultHasher::new();
        let view = self.view();
        (
            self.show_video,
            self.tab as u8,
            self.tabs[self.tab as usize].len(),
            view.entries.len(),
            view.state.offset(),
            view.loading,
            self.queue.items.len(),
            self.queue_state.offset(),
        )
            .hash(&mut h);
        // The preview pane's text changes with the selection and its scrolling.
        if self.show_preview && !self.show_video {
            (
                view.state.selected(),
                self.queue_state.selected(),
                self.preview_scroll,
            )
                .hash(&mut h);
        }
        (
            self.busy.is_some(),
            self.show_help,
            self.show_hud,
            self.open_menu(),
            self.account_ui.is_some(),
            self.video_menu.is_some(),
            &self.status,
            self.player.as_ref().map(|p| &p.title),
            matches!(self.focus, Focus::Search),
        )
            .hash(&mut h);
        h.finish()
    }

    /// Forget what the last frame asked for; ui::draw sets it again.
    fn clear_wants(&mut self) {
        self.thumb_wants.clear();
        self.vote_wants.clear();
        self.detail_wants.clear();
        self.images.clear();
    }

    fn set_preset(&mut self, i: usize) {
        self.preset = i;
        self.effects.apply_preset(&PRESETS[i]);
    }
}

/// The video id of a YouTube watch, youtu.be or shorts URL.
fn video_id(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.trim_start_matches("www.").trim_start_matches("m.");
    let id = match host {
        "youtu.be" => path.split(['?', '&', '#', '/']).next(),
        "youtube.com" | "music.youtube.com" => {
            if let Some(q) = path.strip_prefix("watch?") {
                q.split('&').find_map(|kv| kv.strip_prefix("v="))
            } else {
                ["shorts/", "live/", "embed/"]
                    .iter()
                    .find_map(|p| path.strip_prefix(p))
                    .and_then(|p| p.split(['?', '&', '#', '/']).next())
            }
        }
        _ => None,
    }?;
    youtube::is_video_id(id).then(|| id.to_string())
}

fn run(term: &mut Term, app: &mut App) -> Result<()> {
    let mut last = Instant::now();
    let mut last_layout = 0;
    while !app.quit {
        let now = Instant::now();
        let dt = (now - last).as_secs_f32().min(0.1);
        last = now;

        let size = term.size()?;
        if let Ok(ws) = crossterm_terminal::window_size()
            && ws.width > 0
            && ws.columns > 0
            && ws.rows > 0
        {
            let cell_w = ws.width as f64 / ws.columns as f64;
            let cell_h = ws.height as f64 / ws.rows as f64;
            app.cell_aspect = (cell_h / cell_w).clamp(1.0, 4.0);
            app.cell_px = (ws.width / ws.columns, ws.height / ws.rows);
        }
        app.tick(dt, Rect::new(0, 0, size.width, size.height));

        // Synchronized output stops the terminal from showing half-drawn frames.
        queue!(term.backend_mut(), BeginSynchronizedUpdate)?;
        app.image_rect = None;
        app.clear_wants();
        term.draw(|f| ui::draw(f, app))?;
        // ratatui only rewrites cells it thinks changed. Titles with characters whose
        // width the terminal sees differently (ambiguous-width symbols, some emoji) shift
        // the rest of their row, and those cells would never be cleaned up. Whenever the
        // layout changes, repaint everything (inside the synchronized update: no flicker).
        let layout = app.layout_signature();
        let wipe = app
            .graphics
            .as_ref()
            .is_some_and(|g| g.needs_wipe(&image_target(app).rects()));
        if layout != last_layout || wipe {
            last_layout = layout;
            term.clear()?;
            if let Some(g) = app.graphics.as_mut() {
                g.forget();
            }
            app.image_rect = None;
            app.clear_wants();
            term.draw(|f| ui::draw(f, app))?;
        }
        draw_image(term, app)?;
        execute!(term.backend_mut(), EndSynchronizedUpdate)?;

        // The settings tab's beat light needs the full rate too.
        let fps = if (app.show_video || app.tab == Tab::Settings) && app.player.is_some()
            || app.audio.shared.test_on()
        {
            app.cfg.fps
        } else {
            20
        };
        let deadline = now + Duration::from_secs_f64(1.0 / fps as f64);
        loop {
            let timeout = deadline.saturating_duration_since(Instant::now());
            if !event::poll(timeout)? {
                break;
            }
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => app.on_key(k),
                Event::Mouse(m) => app.on_mouse(m),
                Event::Paste(text) => app.on_paste(&text),
                _ => {}
            }
            if app.quit {
                break;
            }
        }
    }
    Ok(())
}

/// What the graphics renderer shows this frame.
enum ImageTarget<'a> {
    Video(Rect),
    /// Thumbnails that have loaded, and where.
    Stills(Vec<(Rect, &'a preview::Thumb)>),
}

impl ImageTarget<'_> {
    fn rects(&self) -> Vec<Rect> {
        match self {
            ImageTarget::Video(r) => vec![*r],
            ImageTarget::Stills(s) => s.iter().map(|s| s.0).collect(),
        }
    }
}

fn image_target(app: &App) -> ImageTarget<'_> {
    let (w, h) = app.frame_dims;
    if let Some(rect) = app.image_rect {
        if w > 0 && app.frame_out.len() >= w * h * 3 {
            return ImageTarget::Video(rect);
        }
        return ImageTarget::Stills(Vec::new());
    }
    let stills = app
        .images
        .iter()
        .filter_map(|(rect, url)| match app.thumbs.get(url) {
            Some(preview::Slot::Ready(t)) => Some((*rect, t)),
            _ => None,
        })
        .collect();
    ImageTarget::Stills(stills)
}

/// Graphics renderer: put the processed frame (or the thumbnails) where ui::draw left
/// room for them.
fn draw_image(term: &mut Term, app: &mut App) -> Result<()> {
    let Some(mut graphics) = app.graphics.take() else {
        return Ok(());
    };
    let out = term.backend_mut();
    let cell = app.cell_px;
    let result = match image_target(app) {
        ImageTarget::Video(rect) => graphics.draw(
            out,
            rect,
            &app.frame_out,
            app.frame_dims,
            cell,
            app.frame_gen,
        ),
        ImageTarget::Stills(s) if s.is_empty() => graphics.clear(out),
        ImageTarget::Stills(s) => {
            let images: Vec<_> = s
                .iter()
                .map(|(rect, t)| (t.id, *rect, t.data.as_slice(), (t.w, t.h)))
                .collect();
            graphics.draw_stills(out, &images, cell)
        }
    };
    app.graphics = Some(graphics);
    Ok(result?)
}

/// The graphics renderer for this terminal, if any. Runs in raw mode, before input is read.
fn pick_graphics(choice: RendererChoice) -> Option<Graphics> {
    let transport = Kitty::detect();
    match choice {
        RendererChoice::Blocks => None,
        // Forced on: trust the user even if detection didn't recognise the terminal.
        RendererChoice::Kitty => Some(Graphics::Kitty(Kitty::new(
            transport.unwrap_or(kitty::Transport::Direct),
        ))),
        RendererChoice::Sixel => Some(Graphics::Sixel(Sixel::new())),
        RendererChoice::Auto => match transport {
            Some(t) => Some(Graphics::Kitty(Kitty::new(t))),
            None => sixel::probe().then(|| Graphics::Sixel(Sixel::new())),
        },
    }
}

fn setup_terminal() -> Result<Term> {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // The GPU code catches its own panics and falls back to the CPU; the app goes on.
        if gpu::in_gpu_code() {
            return;
        }
        restore_terminal();
        hook(info);
    }));
    enable_raw_mode()?;
    let mut out = BufWriter::with_capacity(1 << 20, stdout());
    execute!(
        out,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste,
        cursor::Hide
    )?;
    Ok(Terminal::new(CrosstermBackend::new(out))?)
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        stdout(),
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        cursor::Show
    );
}

fn main() -> Result<()> {
    let mut cfg = parse_args()?;
    check_tool("yt-dlp", "--version")?;
    check_tool("ffmpeg", "-version")?;

    // Command-line cookies win for this session; otherwise use the saved account.
    youtube::remove_cookie_copies(false);
    let mut startup_error = None;
    let signed_in = if let Some(auth) = cfg.auth.take() {
        youtube::set_auth(Some(auth));
        Some("command-line cookies".to_string())
    } else {
        match account::load().and_then(|a| a.map(|a| Ok((a.auth()?, a))).transpose()) {
            Ok(Some((auth, account))) => {
                youtube::set_auth(Some(auth));
                Some(account.describe())
            }
            Ok(None) => None,
            Err(e) => {
                startup_error = Some((format!("sign-in: {e:#}"), true));
                None
            }
        }
    };

    let audio = AudioOut::open()?;
    audio.shared.set_volume(cfg.volume);

    let mut term = setup_terminal()?;
    let graphics = pick_graphics(cfg.renderer);
    player::HW_DECODE.store(cfg.hwdec, std::sync::atomic::Ordering::Relaxed);
    let gpu = cfg.gpu;
    let mut app = App::new(cfg, audio, signed_in, graphics);
    if gpu {
        app.effects.use_gpu();
    }
    if startup_error.is_some() {
        app.status = startup_error;
    }
    let result = run(&mut term, &mut app);
    if let Some(g) = app.graphics.as_mut() {
        let _ = g.clear(term.backend_mut());
        let _ = std::io::Write::flush(term.backend_mut());
    }
    app.drop_player();
    app.cancel_downloads();
    drop(app);
    restore_terminal();
    youtube::remove_cookie_copies(true);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_ids_from_urls() {
        let id = Some("dQw4w9WgXcQ".to_string());
        assert_eq!(video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ"), id);
        assert_eq!(
            video_id("https://youtube.com/watch?list=RD1&v=dQw4w9WgXcQ&t=3"),
            id
        );
        assert_eq!(video_id("https://youtu.be/dQw4w9WgXcQ?si=x"), id);
        assert_eq!(video_id("https://m.youtube.com/shorts/dQw4w9WgXcQ"), id);
        assert_eq!(video_id("https://vimeo.com/watch?v=dQw4w9WgXcQ"), None);
        assert_eq!(video_id("https://www.youtube.com/watch?v=short"), None);
    }
}
