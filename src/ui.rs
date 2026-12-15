use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, ListState, Paragraph, Widget};

use crate::account::BROWSERS;
use crate::analysis::{Analyzer, Band, SENS_MAX, SLICE_HZ, SLICES, slice_hz};
use crate::download;
use crate::effects::{Fx, PRESETS};
use crate::preview::{self, Slot};
use crate::textinput::TextInput;
use crate::votes::Votes;
use crate::youtube::{Details, Entry, Kind};
use crate::{
    AccountUi, App, Focus, FxPage, MenuPage, RES_STEPS, Renderer, Tab, VIDEO_ACTIONS, VideoMenu,
};
use ratatui::layout::Position;

pub const HUD_HEIGHT: u16 = 2;
const ACCENT: Color = Color::Rgb(255, 40, 60);
const DIM: Color = Color::Rgb(95, 95, 110);
const CHANNEL: Color = Color::Rgb(120, 180, 255);
const SPINNER: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];
const BARS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
/// Narrower lists than this get no preview pane.
const PREVIEW_MIN_WIDTH: u16 = 90;

/// Narrowest grid card, in cells (the gap to the next card not counted).
const CARD_MIN_WIDTH: u16 = 26;
/// Text rows under a card's thumbnail: two of title, channel, numbers, votes.
const CARD_TEXT_ROWS: u16 = 5;
const SELECTED_BG: Color = Color::Rgb(70, 10, 20);
const LIKE: Color = Color::Rgb(80, 200, 120);

/// Width of the effects side menu.
const FX_MENU_WIDTH: u16 = 34;

/// Rows the HUD takes at the bottom of the player: none while it's hidden.
fn hud_rows(hud: bool) -> u16 {
    if hud { HUD_HEIGHT } else { 0 }
}

/// The part of the screen the video may use: everything above the HUD (all of it while
/// the HUD is hidden), left of the effects menu or above the frequency panel when one is
/// open.
pub fn video_area(area: Rect, menu: Option<FxPage>, hud: bool) -> Rect {
    let mut video = Rect {
        height: area.height.saturating_sub(hud_rows(hud)),
        ..area
    };
    match menu {
        Some(FxPage::Effects) => video.width -= fx_menu_area(area, hud).width,
        Some(FxPage::Freq) => video.height -= freq_panel_area(area, hud).height,
        None => {}
    }
    video
}

/// Where the frequency panel goes: the full width, right above the HUD. About half the
/// screen, so the columns are tall, but the video keeps a few rows.
fn freq_panel_area(area: Rect, hud: bool) -> Rect {
    let room = area.height.saturating_sub(hud_rows(hud));
    let height = (room / 2).clamp(14, 30).min(room.saturating_sub(4));
    Rect {
        y: area.y + room - height,
        height,
        ..area
    }
}

/// Where the effects menu goes: the right edge, above the HUD.
fn fx_menu_area(area: Rect, hud: bool) -> Rect {
    let width = FX_MENU_WIDTH.min(area.width / 2);
    Rect {
        x: area.right() - width,
        width,
        height: area.height.saturating_sub(hud_rows(hud)),
        ..area
    }
}

/// Which effect (index into `Fx::ALL`) a click at `pos` lands on in the menu.
pub fn fx_row_at(app: &App, pos: Position) -> Option<usize> {
    let rect = app.fx_menu_rect?;
    if !rect.contains(pos) {
        return None;
    }
    app.fx_rows.iter().find(|r| r.0 == pos.y).map(|r| r.1)
}

/// The largest cell rectangle with the picture's aspect ratio, centered in `area`.
/// `cell_aspect` is cell height / cell width in pixels.
fn fit_cells(area: Rect, aspect: f64, cell_aspect: f64) -> Rect {
    let mut cols = area.width as f64;
    let mut rows = cols / aspect / cell_aspect;
    if rows > area.height as f64 {
        rows = area.height as f64;
        cols = rows * aspect * cell_aspect;
    }
    centered(
        area,
        (cols.round() as u16).max(1),
        (rows.round() as u16).max(1),
    )
}

/// Decode size in pixels for a video area. Each cell shows two vertically stacked
/// pixels (half blocks), which makes pixels roughly square.
pub fn fit(area: Rect, aspect: f64, max_width: u16) -> (usize, usize) {
    let max_w = area.width.min(max_width).max(2) as f64;
    let max_h = (area.height as f64 * 2.0).max(2.0);
    let (mut w, mut h) = (max_w, max_w / aspect);
    if h > max_h {
        h = max_h;
        w = h * aspect;
    }
    ((w as usize).max(2) & !1, (h as usize).max(2) & !1)
}

pub fn draw(f: &mut Frame, app: &mut App) {
    // Click targets are set again by whatever gets drawn this frame.
    app.fx_button = None;
    app.channel_button = None;
    app.preview_text = None;
    app.bypass_button = None;
    app.loop_button = None;
    app.save_video_button = None;
    app.save_audio_button = None;
    app.dimmer_button = None;
    app.brighter_button = None;
    app.fx_menu_rect = None;
    app.fx_rows.clear();
    app.fx_tabs.clear();
    app.freq_geom = None;
    // Until the first frame arrives the browser stays up, with the spinner over it.
    let loading = app
        .player
        .as_ref()
        .is_none_or(|p| p.current.is_none() && p.video_error().is_none());
    if app.show_video && !loading {
        draw_player(f, app);
    } else {
        draw_browser(f, app);
    }
    let waiting = (app.show_video && loading).then(|| "buffering".to_string());
    // Overlays hide the preview image, which would cover their background.
    if waiting.is_some()
        || app.busy.is_some()
        || app.account_ui.is_some()
        || app.video_menu.is_some()
        || app.show_help
    {
        app.images.clear();
    }
    if let Some(msg) = app.busy.as_ref().or(waiting.as_ref()) {
        let spin = SPINNER[(app.ticks / 2) as usize % SPINNER.len()];
        let text = format!(" {spin} {msg} ");
        let width = (Span::raw(&text).width() as u16 + 4).min(f.area().width);
        let rect = centered(f.area(), width, 3);
        f.render_widget(Clear, rect);
        f.render_widget(
            Paragraph::new(text)
                .fg(Color::White)
                .block(rounded().border_style(Style::new().fg(ACCENT))),
            rect,
        );
    }
    if app.account_ui.is_some() {
        draw_account(f, app);
    } else if let Some(menu) = &app.video_menu {
        draw_video_menu(f, menu, app.ticks);
    }
    if app.show_help {
        draw_help(f, app.show_video);
    }
}

fn rounded() -> Block<'static> {
    Block::bordered().border_type(BorderType::Rounded)
}

fn draw_browser(f: &mut Frame, app: &mut App) {
    let search_tab = app.tab == Tab::Search;
    let [header, search, list, playing, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(if search_tab { 3 } else { 0 }),
        Constraint::Min(1),
        Constraint::Length(u16::from(app.active)),
        Constraint::Length(1),
    ])
    .areas(f.area());

    // Header: logo, tabs, account.
    let mut spans = vec![
        Span::styled(
            " ▓▒░ YTFX ░▒▓ ",
            Style::new().fg(Color::Black).bg(ACCENT).bold(),
        ),
        Span::raw(" "),
    ];
    for (i, tab) in Tab::ALL.iter().enumerate() {
        let style = if *tab == app.tab {
            Style::new()
                .fg(Color::White)
                .bg(Color::Rgb(70, 10, 20))
                .bold()
        } else {
            Style::new().fg(DIM)
        };
        let label = match tab {
            Tab::Queue if !app.queue.items.is_empty() => {
                format!(" {} {} ({}) ", i + 1, tab.label(), app.queue.items.len())
            }
            _ => format!(" {} {} ", i + 1, tab.label()),
        };
        spans.push(Span::styled(label, style));
    }
    let account = match &app.signed_in {
        Some(how) => Span::styled(format!("● {how} "), Style::new().fg(CHANNEL)),
        None => Span::styled("L sign in ", Style::new().fg(DIM)),
    };
    // Only as wide as its text, so the tabs keep the room on narrower terminals.
    let account_width = (account.width() as u16).min(30);
    let [tabs_area, account_area] =
        Layout::horizontal([Constraint::Min(1), Constraint::Length(account_width)]).areas(header);
    f.render_widget(Paragraph::new(Line::from(spans)), tabs_area);
    f.render_widget(
        Paragraph::new(Line::from(account)).alignment(Alignment::Right),
        account_area,
    );

    let search_focused = matches!(app.focus, Focus::Search);
    app.search_rect = None;
    if search_tab {
        let field = search.inner(Margin::new(1, 1));
        app.search_rect = Some(field);
        let line = if search_focused {
            input_line(&app.query, field.width.into())
        } else if app.query.is_empty() {
            Line::from(Span::styled(
                "press / to search, or paste a YouTube URL",
                Style::new().fg(DIM),
            ))
        } else {
            Line::from(app.query.as_str())
        };
        f.render_widget(
            Paragraph::new(line).block(
                rounded()
                    .title(format!(" search {} (ctrl-t) ", app.search_kind.label()))
                    .border_style(Style::new().fg(if search_focused { ACCENT } else { DIM })),
            ),
            search,
        );
    }

    let border = Style::new().fg(if search_focused { DIM } else { ACCENT });
    let (list, pane) =
        if app.show_preview && list.width >= PREVIEW_MIN_WIDTH && app.tab != Tab::Settings {
            let width = (list.width * 2 / 5).clamp(36, 72);
            let [list, pane] =
                Layout::horizontal([Constraint::Min(1), Constraint::Length(width)]).areas(list);
            (list, Some(pane))
        } else {
            (list, None)
        };
    match app.tab {
        Tab::Queue => draw_queue(f, app, list, border),
        Tab::Settings => draw_settings(f, app, list, border),
        _ => draw_list(f, app, list, border),
    }
    if let Some(pane) = pane {
        draw_preview(f, app, pane);
    }

    if app.active {
        draw_now_playing(f, app, playing);
    }

    let footer_line = match &app.status {
        Some((msg, true)) => Line::from(Span::styled(format!(" ✗ {msg}"), Style::new().fg(ACCENT))),
        Some((msg, false)) => Line::from(Span::styled(
            format!(" {msg}"),
            Style::new().fg(Color::Gray),
        )),
        None if app.tab == Tab::Queue => hints(&[
            ("enter", "play"),
            ("x", "remove"),
            ("R", "radio"),
            ("S", "shuffle"),
            ("1-7", "tabs"),
            ("?", "help"),
        ]),
        None if app.tab == Tab::Settings => hints(&[
            ("←→", "delay ±10 ms"),
            ("shift", "±50 ms"),
            ("0", "no delay"),
            ("t", "sync test"),
            ("1-7", "tabs"),
            ("?", "help"),
        ]),
        None if app.tab == Tab::History => hints(&[
            ("enter", "play"),
            ("x", "forget"),
            ("r", "radio"),
            ("a", "queue"),
            ("S", "shuffle all"),
            ("1-7", "tabs"),
            ("?", "help"),
        ]),
        None => hints(&[
            ("enter", "play/open"),
            ("c", "channel"),
            ("r", "radio"),
            ("a", "queue"),
            ("o", "like/save"),
            ("S", "shuffle all"),
            ("1-7", "tabs"),
            ("L", "account"),
            ("?", "help"),
        ]),
    };
    f.render_widget(Paragraph::new(footer_line), footer);
}

/// The settings tab: the audio output delay, a sync test (clicks and a flash) and a
/// beat light to set it by.
fn draw_settings(f: &mut Frame, app: &mut App, area: Rect, border: Style) {
    let block = rounded().title(" settings ").border_style(border);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let ms = app.audio_delay_ms;
    let max = crate::audio::MAX_DELAY_MS;
    let bar_w = inner.width.saturating_sub(8).min(50) as u32;
    let knob = (ms * bar_w.saturating_sub(1)).checked_div(max).unwrap_or(0);
    let bar: String = (0..bar_w)
        .map(|j| match j.cmp(&knob) {
            std::cmp::Ordering::Less => '━',
            std::cmp::Ordering::Equal => '●',
            std::cmp::Ordering::Greater => '─',
        })
        .collect();
    let (fill, rest) = bar.split_at(bar.char_indices().nth(knob as usize).map_or(0, |c| c.0));
    let testing = app.audio.shared.test_on();
    let light = if testing {
        Line::styled(
            "   t / enter: stop the test (leaving this tab stops it too)",
            Style::new().fg(DIM),
        )
    } else if app.player.is_some() {
        let glow = app.heard_pulse.clamp(0.0, 1.0);
        let lit = |c: u8, a: u8| (f32::from(c) + (f32::from(a) - f32::from(c)) * glow) as u8;
        Line::from(vec![
            Span::styled("   beat light  ", Style::new().fg(Color::Gray)),
            Span::styled(
                "        ",
                Style::new().bg(Color::Rgb(lit(30, 255), lit(10, 40), lit(16, 60))),
            ),
            Span::styled(
                "  or set the delay until it flashes with each kick you hear",
                Style::new().fg(DIM),
            ),
        ])
    } else {
        Line::styled(
            "   while a video plays, a beat light shows here too",
            Style::new().fg(DIM),
        )
    };
    let lines = vec![
        Line::raw(""),
        Line::from(vec![
            Span::styled(" › audio delay  ", Style::new().fg(Color::White).bold()),
            Span::styled(format!("{ms} ms"), Style::new().fg(ACCENT).bold()),
        ]),
        Line::from(vec![
            Span::raw("   "),
            Span::styled(fill.to_string(), Style::new().fg(ACCENT)),
            Span::styled(rest.to_string(), Style::new().fg(DIM)),
            Span::styled(format!(" {max} ms"), Style::new().fg(DIM)),
        ]),
        Line::raw(""),
        Line::styled(
            "   Holds back the video and the effects so they line up with what you hear.",
            Style::new().fg(Color::Gray),
        ),
        Line::styled(
            "   Bluetooth headphones usually need about 150-300 ms; wired output needs none.",
            Style::new().fg(Color::Gray),
        ),
        Line::raw(""),
        Line::from(vec![
            Span::styled("   sync test  ", Style::new().fg(Color::White).bold()),
            Span::styled(
                if testing {
                    "on: a click every 0.6 s (every 4th higher) and a flash"
                } else {
                    "t / enter: play clicks and show a flash for each"
                },
                Style::new().fg(if testing { ACCENT } else { Color::Gray }),
            ),
        ]),
        Line::styled(
            "   set the delay until each flash comes with its click, the big ones with the high clicks",
            Style::new().fg(DIM),
        ),
        light,
        Line::raw(""),
        Line::styled(
            "   ←→ ±10 ms   shift ←→ ±50 ms   0 no delay   t test   in the player: , . ±10 ms",
            Style::new().fg(DIM),
        ),
        Line::raw(""),
        Line::from(vec![
            Span::styled("   effects  ", Style::new().fg(Color::White).bold()),
            Span::styled(app.effects.backend(), Style::new().fg(Color::Gray)),
            Span::styled("   video decoding  ", Style::new().fg(Color::White).bold()),
            Span::styled(
                if crate::player::HW_DECODE.load(std::sync::atomic::Ordering::Relaxed) {
                    "gpu when ffmpeg can (-hwaccel auto)"
                } else {
                    "cpu (--no-hwdec)"
                },
                Style::new().fg(Color::Gray),
            ),
        ]),
    ];
    let text_h = lines.len() as u16;
    f.render_widget(Paragraph::new(lines), inner);

    // The flash, under the text, timed by the clicks that have been heard.
    let room = Rect {
        y: inner.y + text_h + 1,
        height: inner.height.saturating_sub(text_h + 1),
        ..inner
    };
    if let Some(heard) = app.audio.shared.heard_test_frames().filter(|_| testing)
        && room.height >= 2
    {
        let (beat, since) = crate::audio::metronome_beat(heard, app.audio.rate);
        let accent = beat.is_multiple_of(crate::audio::ACCENT_EVERY);
        draw_sync_flash(f, room, accent, since, beat);
    }
}

/// The sync test's flash: a block that lights at each heard click and fades in 0.15 s.
/// Accented clicks get a wider, brighter block.
fn draw_sync_flash(f: &mut Frame, room: Rect, accent: bool, since: f64, beat: u64) {
    const FADE: f64 = 0.15;
    let glow = (1.0 - since / FADE).clamp(0.0, 1.0) as f32;
    let lit = |c: u8, a: u8| (f32::from(c) + (f32::from(a) - f32::from(c)) * glow) as u8;
    let color = if accent {
        Color::Rgb(lit(25, 255), lit(25, 255), lit(30, 255))
    } else {
        Color::Rgb(lit(25, 255), lit(10, 40), lit(14, 60))
    };
    let (w, h) = if accent { (40, 7) } else { (24, 5) };
    let rect = Rect {
        x: room.x + 3,
        width: w.min(room.width.saturating_sub(3)),
        height: h.min(room.height - 1),
        ..room
    };
    f.render_widget(Block::new().style(Style::new().bg(color)), rect);
    let n = crate::audio::ACCENT_EVERY;
    let count: String = (0..n)
        .map(|i| if i == beat % n { "● " } else { "○ " })
        .collect();
    f.render_widget(
        Paragraph::new(format!("   {count}")).fg(Color::Gray),
        Rect {
            y: rect.bottom(),
            height: 1,
            ..room
        },
    );
}

fn draw_list(f: &mut Frame, app: &mut App, area: Rect, border: Style) {
    let spin = SPINNER[(app.ticks / 2) as usize % SPINNER.len()];
    let stack = &app.tabs[app.tab as usize];
    let path: Vec<&str> = stack.iter().map(|v| v.title.as_str()).collect();
    let view = stack.last().expect("tab stacks are never empty");
    let mut title = format!(" {} ", path.join(" › "));
    if view.loading {
        title.push_str(&format!("{spin} "));
    } else if !view.entries.is_empty() {
        title.push_str(&format!("({}) ", view.entries.len()));
    }
    let block = rounded().title(title).border_style(border);

    if view.entries.is_empty() {
        let (msg, color) = match &view.note {
            _ if view.loading => (format!("{spin} loading"), DIM),
            Some((msg, true)) => (format!("✗ {msg}"), ACCENT),
            Some((msg, false)) => (msg.clone(), DIM),
            None if app.tab == Tab::Search => ("type a search and press enter".into(), DIM),
            None => (String::new(), DIM),
        };
        let inner = block.inner(area);
        f.render_widget(block, area);
        f.render_widget(
            Paragraph::new(msg)
                .fg(color)
                .alignment(Alignment::Center)
                .wrap(ratatui::widgets::Wrap { trim: true }),
            centered(inner, inner.width, inner.height.min(3)),
        );
        return;
    }

    let inner = block.inner(area);
    f.render_widget(block, area);
    // Draw with a copy of the visible entries and the selection; the cards need `app`.
    let mut state = view.state.clone();
    let entries = view.entries.clone();
    draw_grid(f, app, inner, &entries, &mut state, None);
    let view = app.tabs[app.tab as usize]
        .last_mut()
        .expect("tab stacks are never empty");
    view.state = state;
}

fn draw_queue(f: &mut Frame, app: &mut App, area: Rect, border: Style) {
    let q = &app.queue;
    let mut title = format!(" queue ({}) ", q.items.len());
    if q.radio {
        title.push_str("· radio ");
    }
    let block = rounded().title(title).border_style(border);
    if q.items.is_empty() {
        f.render_widget(
            Paragraph::new("empty: play a playlist or feed, press r for radio, or a to add videos")
                .fg(DIM)
                .alignment(Alignment::Center)
                .block(block),
            area,
        );
        return;
    }
    let playing = app.active.then_some(q.pos);
    let entries = q.items.clone();
    if app.queue_state.selected().is_none() {
        app.queue_state.select(Some(q.pos));
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    let mut state = app.queue_state.clone();
    draw_grid(f, app, inner, &entries, &mut state, playing);
    app.queue_state = state;
}

/// Cards in rows: thumbnail, title, channel, numbers and the like ratio. Scrolls by
/// whole rows to keep the selection in view; `state`'s offset is the first card shown.
/// `playing` marks the queue's current video.
fn draw_grid(
    f: &mut Frame,
    app: &mut App,
    area: Rect,
    entries: &[Entry],
    state: &mut ListState,
    playing: Option<usize>,
) {
    let cols = ((area.width + 1) / (CARD_MIN_WIDTH + 1)).max(1);
    let card_w = ((area.width + 1) / cols).saturating_sub(1).max(1);
    // Thumbnails at 16:9 in pixels, but never so tall that no card fits.
    let full_thumb = ((card_w as f64 * 9.0 / 16.0 / app.cell_aspect).round() as u16)
        .min(area.height.saturating_sub(CARD_TEXT_ROWS));
    // Rows by rounding, not flooring: when a row only just misses (the now-playing line
    // took the last screen row), shorter thumbnails beat an empty band at the bottom.
    let rows = ((area.height + 1) as f64 / (full_thumb + CARD_TEXT_ROWS + 1) as f64)
        .round()
        .max(1.0) as u16;
    let thumb_h = ((area.height + 1) / rows)
        .saturating_sub(CARD_TEXT_ROWS + 1)
        .min(full_thumb);
    let card_h = thumb_h + CARD_TEXT_ROWS;
    let (cols_n, rows_n) = (cols as usize, rows as usize);
    app.grid = (cols_n, rows_n);

    let sel = state
        .selected()
        .unwrap_or(0)
        .min(entries.len().saturating_sub(1));
    let total_rows = entries.len().div_ceil(cols_n);
    let mut first = state.offset() / cols_n;
    let sel_row = sel / cols_n;
    if sel_row < first {
        first = sel_row;
    } else if sel_row >= first + rows_n {
        first = sel_row + 1 - rows_n;
    }
    first = first.min(total_rows.saturating_sub(rows_n));
    *state.offset_mut() = first * cols_n;

    let shown = entries
        .iter()
        .enumerate()
        .skip(first * cols_n)
        .take(rows_n * cols_n);
    for (i, e) in shown {
        let slot = i - first * cols_n;
        let (r, c) = ((slot / cols_n) as u16, (slot % cols_n) as u16);
        let rect = Rect {
            x: area.x + c * (card_w + 1),
            y: area.y + r * (card_h + 1),
            width: card_w,
            height: card_h,
        }
        .intersection(area);
        draw_card(f, app, e, rect, thumb_h, i == sel, playing == Some(i));
    }
}

/// One grid card. The thumbnail fills the top `thumb_h` rows (avatars and odd shapes
/// are centered in it); the selection colours the text rows, never the image, which
/// a sixel image would hide.
fn draw_card(
    f: &mut Frame,
    app: &mut App,
    e: &Entry,
    rect: Rect,
    thumb_h: u16,
    selected: bool,
    playing: bool,
) {
    if thumb_h >= 2 {
        let size = match e.kind {
            Kind::Channel => preview::SQUARE,
            _ => preview::WIDE,
        };
        let room = Rect {
            height: thumb_h,
            ..rect
        };
        let img = fit_cells(room, size.0 as f64 / size.1 as f64, app.cell_aspect);
        draw_thumbnail(f, app, e, img, size);
    }
    let text = Rect {
        y: rect.y + thumb_h,
        height: rect.height.saturating_sub(thumb_h),
        ..rect
    };
    let width = text.width as usize;
    let bg = if selected { SELECTED_BG } else { Color::Reset };
    f.render_widget(Block::new().bg(bg), text);

    let mut title = Vec::new();
    if playing {
        title.push(Span::styled("♪ ", Style::new().fg(ACCENT).bold()));
    } else if selected {
        title.push(Span::styled("▶ ", Style::new().fg(ACCENT).bold()));
    }
    match e.kind {
        Kind::Video => {}
        // Not ☰: Unicode 16 made the trigrams wide, and terminals disagree on that.
        Kind::Playlist => title.push(Span::styled("≡ ", Style::new().fg(ACCENT))),
        Kind::Channel => title.push(Span::styled("◉ ", Style::new().fg(CHANNEL))),
    }
    title.push(Span::styled(
        e.title.as_str(),
        Style::new().fg(Color::White).bold(),
    ));
    f.render_widget(
        Paragraph::new(Line::from(title)).wrap(ratatui::widgets::Wrap { trim: true }),
        Rect {
            height: text.height.min(2),
            ..text
        },
    );

    let video = e.kind == Kind::Video && crate::youtube::is_video_id(&e.target);
    let details = if video {
        app.detail_wants.push(e.target.clone());
        match app.details.get(&e.target) {
            Some(Slot::Ready(d)) => Some(d),
            _ => None,
        }
    } else {
        None
    };
    let mut lines = Vec::new();
    // Channel on the left, length on the right.
    let length = e
        .duration
        .map(|d| format!(" {}", fmt_time(d)))
        .unwrap_or_default();
    let room = width.saturating_sub(length.chars().count());
    let who = if e.kind != Kind::Channel && !e.channel.is_empty() {
        Span::styled(truncate(&e.channel, room), Style::new().fg(CHANNEL))
    } else if let Some(handle) = &e.meta.handle {
        Span::styled(truncate(handle, room), Style::new().fg(DIM))
    } else {
        Span::raw("")
    };
    let pad = room.saturating_sub(who.width());
    lines.push(Line::from(vec![
        who,
        Span::raw(" ".repeat(pad)),
        Span::styled(length, Style::new().fg(Color::Gray)),
    ]));

    let mut stats = Vec::new();
    if e.meta.live {
        stats.push("● LIVE".to_string());
    }
    if let Some(v) = e.views {
        stats.push(format!("{} views", fmt_count(v)));
    }
    if let Some(w) = e.meta.watching {
        stats.push(format!("{} watching", fmt_count(w)));
    }
    if let Some(n) = e.meta.followers {
        stats.push(format!("{} subs", fmt_count(n)));
    }
    if let Some(day) = details.and_then(|d| d.uploaded) {
        stats.push(fmt_age(day, true));
    }
    lines.push(Line::styled(
        truncate(&stats.join(" · "), width),
        Style::new().fg(Color::Gray),
    ));

    if video {
        app.vote_wants.push(e.target.clone());
        lines.push(match app.votes.get(&e.target) {
            Some(Slot::Ready(v)) => votes_line(*v, width),
            Some(Slot::Loading) | None => Line::styled("…", Style::new().fg(DIM)),
            Some(Slot::Failed) => Line::default(),
        });
    }
    f.render_widget(
        Paragraph::new(lines),
        Rect {
            y: text.y + 2,
            height: text.height.saturating_sub(2),
            ..text
        },
    );
}

/// `▲12K ━━━━━━━━──── 96%`: likes and a bar of the like share (green) against the
/// estimated dislikes (red).
fn votes_line(v: Votes, width: usize) -> Line<'static> {
    let Some(ratio) = v.ratio() else {
        return Line::styled("no votes", Style::new().fg(DIM));
    };
    let likes = format!("▲{} ", fmt_count(v.likes));
    let pct = format!(" {:.0}%", ratio * 100.0);
    let bar_w = width
        .saturating_sub(likes.chars().count() + pct.chars().count())
        .min(16);
    let lit = ((ratio * bar_w as f64).round() as usize).min(bar_w);
    Line::from(vec![
        Span::styled(likes, Style::new().fg(LIKE)),
        Span::styled("━".repeat(lit), Style::new().fg(LIKE)),
        Span::styled("━".repeat(bar_w - lit), Style::new().fg(ACCENT)),
        Span::styled(pct, Style::new().fg(Color::Gray)),
    ])
}

/// The mark in front of the title: playing or paused. Not "⏸", which many terminals
/// draw as a colour emoji, nor "▮", which most monospace fonts lack: one from a fallback
/// font stands taller than the line.
fn play_icon(paused: bool) -> &'static str {
    if paused { "∥" } else { "▶" }
}

/// How many cells of the HUD the title gets.
const TITLE_CELLS: usize = 48;
/// How long a title that is too long stands still before it starts to move, in seconds.
const MARQUEE_HOLD: f64 = 2.0;
/// How fast it moves, in cells per second.
const MARQUEE_SPEED: f64 = 5.0;
/// What separates the end of the title from its start as it comes around again.
const MARQUEE_GAP: &str = "   ·   ";

/// How long the HUD has shown this title, in seconds: the clock starts over with each
/// new title, so every video starts at the head of its name.
fn title_shown_for(title: &str) -> f64 {
    use std::sync::Mutex;
    use std::time::Instant;
    static SHOWN: Mutex<Option<(String, Instant)>> = Mutex::new(None);
    let mut shown = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
    match &*shown {
        Some((t, since)) if t == title => since.elapsed().as_secs_f64(),
        _ => {
            *shown = Some((title.to_string(), Instant::now()));
            0.0
        }
    }
}

/// `s` as it fits in `width` cells. One that is too long moves through them, round and
/// round, so all of it gets read: it stands still at its start for a moment each lap.
/// `elapsed` is how long it has been shown, in seconds.
fn marquee(s: &str, width: usize, elapsed: f64) -> String {
    use unicode_width::UnicodeWidthChar;
    let cell = |c: char| c.width().unwrap_or(0);
    let lap: Vec<char> = s.chars().chain(MARQUEE_GAP.chars()).collect();
    let lap_w: usize = lap.iter().map(|&c| cell(c)).sum();
    if Span::raw(s).width() <= width {
        return s.to_string();
    }
    let period = MARQUEE_HOLD + lap_w as f64 / MARQUEE_SPEED;
    let moving = (elapsed.max(0.0) % period - MARQUEE_HOLD).max(0.0);
    let skip = ((moving * MARQUEE_SPEED) as usize).min(lap_w - 1);

    let mut out = String::new();
    let (mut at, mut used) = (0, 0);
    for &c in lap.iter().cycle() {
        let w = cell(c);
        if at < skip {
            at += w;
            // A wide character cut in half at the left edge leaves a blank cell.
            if at > skip {
                out.push(' ');
                used += at - skip;
            }
            continue;
        }
        if used + w > width {
            break;
        }
        out.push(c);
        used += w;
        if used == width {
            break;
        }
    }
    // Always the same width, or the progress bar next to it would jitter.
    out.extend(std::iter::repeat_n(' ', width - used));
    out
}

/// `s` cut to `width` cells, with an ellipsis when it was longer.
fn truncate(s: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    if Span::raw(s).width() <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

/// The selected entry's thumbnail and details, to the right of the list.
fn draw_preview(f: &mut Frame, app: &mut App, area: Rect) {
    let block = rounded()
        .title(" preview ")
        .border_style(Style::new().fg(DIM));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let entry = if app.tab == Tab::Queue {
        app.queue_state
            .selected()
            .and_then(|i| app.queue.items.get(i))
    } else {
        app.view().selected().map(|(_, e)| e)
    };
    let Some(e) = entry.cloned() else {
        return;
    };
    if app.preview_for.as_deref() != Some(e.target.as_str()) {
        app.preview_for = Some(e.target.clone());
        app.preview_scroll = 0;
    }
    let video = e.kind == Kind::Video && crate::youtube::is_video_id(&e.target);
    if video {
        // Ahead of the cards: the pane's video is the one being looked at.
        app.detail_wants.insert(0, e.target.clone());
        app.vote_wants.insert(0, e.target.clone());
    }
    let details = match app.details.get(&e.target) {
        Some(Slot::Ready(d)) if video => Some(d.clone()),
        _ => None,
    };
    let votes = match app.votes.get(&e.target) {
        Some(Slot::Ready(v)) if video => Some(*v),
        _ => None,
    };
    let loading =
        video && details.is_none() && !matches!(app.details.get(&e.target), Some(Slot::Failed));

    // Thumbnail on top, at most half the pane, keeping its aspect ratio.
    let size = match e.kind {
        Kind::Channel => preview::SQUARE,
        _ => preview::WIDE,
    };
    let mut text_area = inner;
    if inner.height >= 8 {
        let room = Rect {
            height: inner.height / 2,
            ..inner
        };
        let img = Rect {
            y: inner.y,
            ..fit_cells(room, size.0 as f64 / size.1 as f64, app.cell_aspect)
        };
        draw_thumbnail(f, app, &e, img, size);
        text_area.y = img.bottom() + 1;
        text_area.height = inner.bottom().saturating_sub(text_area.y);
    }

    let hint = match (app.tab, e.kind) {
        (Tab::Queue, _) => "enter play   x remove",
        (Tab::History, Kind::Video) => "enter play   r radio   a queue   x forget",
        (_, Kind::Video) => "enter play   r radio   a queue",
        (_, Kind::Playlist) => "enter open",
        (_, Kind::Channel) => "enter open uploads",
    };
    if text_area.height > 1 {
        let hint_row = Rect {
            y: text_area.bottom() - 1,
            height: 1,
            ..text_area
        };
        f.render_widget(Paragraph::new(hint).fg(DIM), hint_row);
        text_area.height -= 1;
    }
    // The channel button, right above the hint.
    if e.kind != Kind::Playlist && text_area.height > 2 {
        let name = if e.kind == Kind::Channel || e.channel.is_empty() {
            "channel".to_string()
        } else {
            e.channel.clone()
        };
        let label = format!(
            " c  {} ",
            truncate(
                &format!("open {name}"),
                (text_area.width as usize).saturating_sub(6)
            )
        );
        let button = Rect {
            y: text_area.bottom() - 1,
            width: (Span::raw(&label).width() as u16).min(text_area.width),
            height: 1,
            ..text_area
        };
        f.render_widget(
            Paragraph::new(label).style(
                Style::new()
                    .fg(Color::White)
                    .bg(Color::Rgb(40, 60, 110))
                    .bold(),
            ),
            button,
        );
        app.channel_button = Some(button);
        text_area.height -= 2;
    }
    // The text scrolls with the mouse wheel; the thumbnail above stays put.
    let text = Paragraph::new(preview_lines(&e, details.as_ref(), votes, loading))
        .wrap(ratatui::widgets::Wrap { trim: true });
    let total = text.line_count(text_area.width) as u16;
    let max = total.saturating_sub(text_area.height);
    app.preview_scroll = app.preview_scroll.min(max);
    app.preview_text = Some(text_area);
    f.render_widget(text.scroll((app.preview_scroll, 0)), text_area);
    // Where the view is in the text, on the pane's right border.
    if max > 0 && text_area.height > 0 {
        let x = text_area.right();
        let pos = (app.preview_scroll as u32 * (text_area.height as u32 - 1) / max as u32) as u16;
        for i in 0..text_area.height {
            let (mark, color) = if i == pos {
                ("┃", ACCENT)
            } else {
                ("│", DIM)
            };
            f.render_widget(
                Paragraph::new(mark).fg(color),
                Rect::new(x, text_area.y + i, 1, 1),
            );
        }
    }
}

/// The thumbnail in `rect`: pixels for the graphics renderer (drawn by main after
/// ratatui), half blocks otherwise, or a placeholder while it loads.
fn draw_thumbnail(f: &mut Frame, app: &mut App, e: &Entry, rect: Rect, size: (usize, usize)) {
    let url = e.thumbnail_url();
    if let Some(url) = &url {
        app.thumb_wants.push((url.clone(), size));
    }
    let placeholder = match url.as_deref().map(|u| (u, app.thumbs.get(u))) {
        Some((url, Some(Slot::Ready(t)))) => {
            if app.renderer == Renderer::Graphics {
                app.images.push((rect, url.to_string()));
            } else {
                let (w, h) = (rect.width as usize, rect.height as usize * 2);
                let data = preview::resample(&t.data, t.w, t.h, w, h);
                f.render_widget(HalfBlocks { data: &data, w, h }, rect);
            }
            return;
        }
        Some((_, Some(Slot::Failed))) | None => "no image".to_string(),
        Some(_) => SPINNER[(app.ticks / 2) as usize % SPINNER.len()].to_string(),
    };
    f.render_widget(Block::new().bg(Color::Rgb(22, 22, 28)), rect);
    f.render_widget(
        Paragraph::new(placeholder)
            .fg(DIM)
            .alignment(Alignment::Center),
        centered(rect, rect.width, 1),
    );
}

/// Kind badge, title, channel, numbers and description, and for videos what their own
/// page adds (`details`, once loaded): upload date, likes, comments, tags and the whole
/// description.
fn preview_lines(
    e: &Entry,
    details: Option<&Details>,
    votes: Option<Votes>,
    loading: bool,
) -> Vec<Line<'static>> {
    let (label, color) = match e.kind {
        Kind::Video => ("VIDEO", Color::Gray),
        Kind::Playlist => ("PLAYLIST", ACCENT),
        Kind::Channel => ("CHANNEL", CHANNEL),
    };
    let tag = |text: String, fg: Color, bg: Color| {
        Span::styled(format!(" {text} "), Style::new().fg(fg).bg(bg).bold())
    };
    let mut badge = vec![tag(label.into(), Color::Black, color)];
    if e.meta.live {
        badge.push(Span::raw(" "));
        badge.push(tag("● LIVE".into(), Color::White, ACCENT));
    }
    if let Some(d) = details {
        if let Some(c) = &d.category {
            badge.push(Span::raw(" "));
            badge.push(tag(c.clone(), Color::White, Color::Rgb(50, 50, 62)));
        }
        if let Some(a) = &d.availability {
            badge.push(Span::raw(" "));
            badge.push(tag(
                a.to_uppercase(),
                Color::Black,
                Color::Rgb(230, 180, 60),
            ));
        }
        if d.age_limit > 0 {
            badge.push(Span::raw(" "));
            badge.push(tag(format!("{}+", d.age_limit), Color::White, ACCENT));
        }
    }
    let mut lines = vec![
        Line::from(badge),
        Line::raw(""),
        Line::styled(e.title.clone(), Style::new().fg(Color::White).bold()),
    ];

    let mut who = Vec::new();
    if e.kind != Kind::Channel && !e.channel.is_empty() {
        who.push(Span::styled(e.channel.clone(), Style::new().fg(CHANNEL)));
    }
    if let Some(handle) = e
        .meta
        .handle
        .as_ref()
        .or(details.and_then(|d| d.handle.as_ref()))
    {
        if !who.is_empty() {
            who.push(Span::raw("  "));
        }
        who.push(Span::styled(handle.clone(), Style::new().fg(DIM)));
    }
    if let Some(n) = e.meta.followers.or(details.and_then(|d| d.followers)) {
        who.push(Span::styled(
            format!("  {} subscribers", fmt_count(n)),
            Style::new().fg(DIM),
        ));
    }
    if !who.is_empty() {
        lines.push(Line::from(who));
    }
    lines.push(Line::raw(""));

    let gray = Style::new().fg(Color::Gray);
    if let Some((y, m, d)) = details.and_then(|d| d.uploaded) {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let month = MONTHS.get(m as usize - 1).copied().unwrap_or("?");
        lines.push(Line::from(vec![
            Span::styled("uploaded  ", Style::new().fg(DIM)),
            Span::styled(format!("{d} {month} {y}"), Style::new().fg(Color::White)),
            Span::styled(format!("  ({})", fmt_age((y, m, d), false)), gray),
        ]));
    }

    let mut stats = Vec::new();
    if let Some(d) = e.duration {
        stats.push(fmt_time(d));
    }
    if let Some(v) = e.views {
        stats.push(format!("{} views", fmt_count(v)));
    }
    if let Some(w) = e.meta.watching {
        stats.push(format!("{} watching", fmt_count(w)));
    }
    if let Some(c) = details.and_then(|d| d.comments) {
        stats.push(format!("{} comments", fmt_count(c)));
    }
    if let Some(n) = details.map(|d| d.chapters).filter(|n| *n > 0) {
        stats.push(format!("{n} chapters"));
    }
    if e.kind == Kind::Channel
        && let Some(n) = e.meta.followers
    {
        stats.push(format!("{} subscribers", fmt_count(n)));
    }
    if !stats.is_empty() {
        lines.push(Line::styled(stats.join(" · "), gray));
    }

    // Likes from the vote API, else from the video page; dislikes only from the API.
    match (votes, details.and_then(|d| d.likes)) {
        (Some(v), _) if v.ratio().is_some() => {
            let mut line = votes_line(v, 44);
            line.spans.insert(
                1,
                Span::styled(
                    format!("▼{} ", fmt_count(v.dislikes)),
                    Style::new().fg(ACCENT),
                ),
            );
            lines.push(line);
        }
        (_, Some(likes)) => lines.push(Line::styled(
            format!("▲{} likes", fmt_count(likes)),
            Style::new().fg(LIKE),
        )),
        _ => {}
    }

    if let Some(d) = details.filter(|d| !d.tags.is_empty()) {
        let mut tags: Vec<String> = Vec::new();
        for t in &d.tags {
            let t = format!("#{}", t.replace(' ', ""));
            if !tags.iter().any(|seen| seen.eq_ignore_ascii_case(&t)) {
                tags.push(t);
            }
        }
        lines.push(Line::styled(tags.join(" "), Style::new().fg(CHANNEL)));
    }
    if loading {
        lines.push(Line::styled("loading details…", Style::new().fg(DIM)));
    }

    let desc = Style::new().fg(Color::Rgb(150, 150, 165));
    match details {
        Some(d) if !d.description.is_empty() => {
            lines.push(Line::raw(""));
            lines.extend(d.description.iter().map(|l| Line::styled(l.clone(), desc)));
        }
        _ => {
            if let Some(d) = &e.meta.description {
                lines.push(Line::raw(""));
                lines.push(Line::styled(d.clone(), desc));
            }
        }
    }
    lines
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil((y, m, d): (i32, u32, u32)) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn today() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    (secs / 86_400) as i64
}

/// How long ago `day` was: "3 weeks ago", or "3w ago" when `short`.
fn fmt_age(day: (i32, u32, u32), short: bool) -> String {
    age_between(days_from_civil(day), today(), short)
}

fn age_between(then: i64, now: i64, short: bool) -> String {
    let days = (now - then).max(0);
    let (n, long, abbr) = match days {
        0 => return "today".into(),
        1..=6 => (days, "day", "d"),
        7..=30 => (days / 7, "week", "w"),
        31..=364 => ((days / 30).max(1), "month", "mo"),
        _ => (days / 365, "year", "y"),
    };
    if short {
        format!("{n}{abbr} ago")
    } else {
        format!("{n} {long}{} ago", if n == 1 { "" } else { "s" })
    }
}

/// One line at the bottom of the browser while something plays in the background.
fn draw_now_playing(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = Vec::new();
    match &app.player {
        Some(p) => {
            let icon = play_icon(p.paused());
            let title: String = p.title.chars().take(50).collect();
            spans.push(Span::styled(
                format!(" {icon} {title} "),
                Style::new().fg(Color::White).bold(),
            ));
            let time = match p.duration {
                Some(d) => format!("{} / {} ", fmt_time(p.position()), fmt_time(d)),
                None => format!("{} ", fmt_time(p.position())),
            };
            spans.push(Span::styled(time, Style::new().fg(Color::Gray)));
        }
        None => {
            let spin = SPINNER[(app.ticks / 2) as usize % SPINNER.len()];
            spans.push(Span::styled(
                format!(" {spin} loading "),
                Style::new().fg(DIM),
            ));
        }
    }
    spans.extend(queue_badge(app));
    spans.push(Span::styled(
        "  v video  space pause  n/N next/prev",
        Style::new().fg(DIM),
    ));
    f.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::new().bg(Color::Rgb(25, 8, 12))),
        area,
    );
}

/// "[3/25] RADIO" when there is a queue.
fn queue_badge(app: &App) -> Vec<Span<'static>> {
    let q = &app.queue;
    let mut spans = Vec::new();
    if q.items.len() > 1 {
        spans.push(Span::styled(
            format!("[{}/{}] ", q.pos + 1, q.items.len()),
            Style::new().fg(Color::Gray),
        ));
    }
    if q.radio {
        spans.push(Span::styled(
            "RADIO ",
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
    }
    spans
}

fn draw_player(f: &mut Frame, app: &mut App) {
    let area = f.area();
    f.render_widget(Block::new().style(Style::new().bg(Color::Black)), area);

    let video = video_area(area, app.open_menu(), app.show_hud);
    let (fw, fh) = app.frame_dims;
    let have_frame = fw > 0 && app.frame_out.len() >= fw * fh * 3;
    if have_frame && app.renderer == Renderer::Graphics {
        // Leave the cells empty; main draws the image here after ratatui is done.
        // Overlays hide it, since the image would cover their background.
        if !app.show_help
            && app.busy.is_none()
            && app.account_ui.is_none()
            && app.video_menu.is_none()
        {
            app.image_rect = Some(fit_cells(video, fw as f64 / fh as f64, app.cell_aspect));
        }
    } else if have_frame {
        let cols = (fw as u16).min(video.width);
        let rows = ((fh / 2) as u16).min(video.height);
        let rect = Rect {
            x: video.x + (video.width - cols) / 2,
            y: video.y + (video.height - rows) / 2,
            width: cols,
            height: rows,
        };
        f.render_widget(
            HalfBlocks {
                data: &app.frame_out,
                w: fw,
                h: fh,
            },
            rect,
        );
    } else if app.player.is_some() {
        let spin = SPINNER[(app.ticks / 2) as usize % SPINNER.len()];
        let error = app
            .player
            .as_ref()
            .filter(|p| !p.retrying())
            .and_then(|p| p.video_error());
        let (msg, color) = match error {
            Some(err) => (format!("✗ video stream failed: {err}"), ACCENT),
            None => (format!("{spin} buffering"), DIM),
        };
        let rect = centered(video, video.width, 1);
        f.render_widget(
            Paragraph::new(msg).fg(color).alignment(Alignment::Center),
            rect,
        );
    }

    match app.open_menu() {
        Some(FxPage::Effects) => draw_fx_menu(f, app, fx_menu_area(area, app.show_hud)),
        Some(FxPage::Freq) => draw_freq_panel(f, app, freq_panel_area(area, app.show_hud)),
        None => {}
    }

    if app.show_hud && area.height > HUD_HEIGHT {
        let hud = Rect {
            y: area.bottom() - HUD_HEIGHT,
            height: HUD_HEIGHT,
            ..area
        };
        draw_hud(f, app, hud);
    }
}

fn draw_fx_menu(f: &mut Frame, app: &mut App, area: Rect) {
    if area.width < 8 || area.height < 6 {
        return;
    }
    const BG: Color = Color::Rgb(14, 6, 9);
    f.render_widget(Clear, area);
    let block = rounded()
        .title(Span::styled(
            " effects ",
            Style::new().fg(Color::White).bold(),
        ))
        .title(
            Line::styled(
                format!(" {}/{} ", app.effects.count(), Fx::ALL.len()),
                Style::new().fg(ACCENT),
            )
            .right_aligned(),
        )
        .border_style(Style::new().fg(ACCENT))
        .style(Style::new().bg(BG));
    let inner = block.inner(area);
    f.render_widget(block, area);
    app.fx_menu_rect = Some(inner);

    let [tabs, head, list, foot] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(3),
    ])
    .areas(inner);

    draw_page_tabs(f, app, tabs);

    f.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled(
                    format!(" {}", PRESETS[app.preset].name),
                    Style::new().fg(Color::White).bold(),
                ),
                Span::styled(
                    format!("  ×{:.1}", app.effects.intensity),
                    Style::new().fg(DIM),
                ),
            ]),
            Line::styled(" p/P preset  [ ] amt  tab page", Style::new().fg(DIM)),
        ]),
        head,
    );

    // Rows: a header before each group, then its effects. Index into Fx::ALL, or None.
    let mut rows: Vec<Option<usize>> = Vec::with_capacity(Fx::ALL.len() + 8);
    for (i, fx) in Fx::ALL.into_iter().enumerate() {
        if i == 0 || Fx::ALL[i - 1].group() != fx.group() {
            rows.push(None);
        }
        rows.push(Some(i));
    }
    let cursor = app.fx_cursor.min(Fx::ALL.len() - 1);
    let at = rows.iter().position(|&r| r == Some(cursor)).unwrap_or(0);
    // Show the group header with the first effect of a group.
    let top = if at > 0 && rows[at - 1].is_none() {
        at - 1
    } else {
        at
    };
    let visible = list.height as usize;
    let max_scroll = rows.len().saturating_sub(visible);
    if top < app.fx_scroll {
        app.fx_scroll = top;
    } else if at >= app.fx_scroll + visible {
        app.fx_scroll = at + 1 - visible;
    }
    app.fx_scroll = app.fx_scroll.min(max_scroll);

    let mut lines = Vec::with_capacity(visible);
    for (n, row) in rows.iter().skip(app.fx_scroll).take(visible).enumerate() {
        let y = list.y + n as u16;
        match *row {
            None => {
                let i = rows[app.fx_scroll + n + 1].unwrap_or(0);
                lines.push(Line::styled(
                    format!(" {}", Fx::ALL[i].group().label()),
                    Style::new().fg(DIM).add_modifier(Modifier::BOLD),
                ));
            }
            Some(i) => {
                let fx = Fx::ALL[i];
                let on = app.effects.is_on(fx);
                let here = i == cursor;
                let mark = if on {
                    Span::styled("● ", Style::new().fg(ACCENT))
                } else {
                    Span::styled("○ ", Style::new().fg(DIM))
                };
                let name = Span::styled(
                    fx.label(),
                    if on {
                        Style::new().fg(Color::White).bold()
                    } else {
                        Style::new().fg(Color::Gray)
                    },
                );
                let line = Line::from(vec![
                    Span::styled(if here { " ›" } else { "  " }, Style::new().fg(ACCENT)),
                    Span::raw(" "),
                    mark,
                    name,
                ]);
                lines.push(if here {
                    line.style(Style::new().bg(Color::Rgb(60, 14, 24)))
                } else {
                    line
                });
                app.fx_rows.push((y, i));
            }
        }
    }
    f.render_widget(Paragraph::new(lines), list);

    // Scroll hints on the border when the list doesn't fit.
    if app.fx_scroll > 0 {
        f.render_widget(
            Paragraph::new("▲").fg(DIM).alignment(Alignment::Right),
            Rect {
                y: list.y,
                height: 1,
                ..list
            },
        );
    }
    if app.fx_scroll < max_scroll {
        f.render_widget(
            Paragraph::new("▼").fg(DIM).alignment(Alignment::Right),
            Rect {
                y: list.bottom() - 1,
                height: 1,
                ..list
            },
        );
    }

    draw_menu_foot(
        f,
        foot,
        Fx::ALL[cursor].about(),
        " spc toggle  c clear  e/esc",
    );
}

fn draw_menu_foot(f: &mut Frame, foot: Rect, about: &str, keys: &str) {
    f.render_widget(
        Paragraph::new(vec![
            Line::styled(
                "─".repeat(foot.width as usize),
                Style::new().fg(Color::Rgb(70, 20, 30)),
            ),
            Line::styled(format!(" {about}"), Style::new().fg(Color::Gray)),
            Line::styled(keys.to_string(), Style::new().fg(DIM)),
        ]),
        foot,
    );
}

/// The menu's page tabs on one row, clickable.
fn draw_page_tabs(f: &mut Frame, app: &mut App, row: Rect) {
    let mut spans = vec![Span::raw(" ")];
    let mut x = row.x + 1;
    for (page, name) in [
        (FxPage::Effects, " effects "),
        (FxPage::Freq, " frequencies "),
    ] {
        let width = name.chars().count() as u16;
        app.fx_tabs.push((
            Rect {
                x,
                width,
                height: 1,
                ..row
            },
            page,
        ));
        x += width + 1;
        spans.push(Span::styled(
            name,
            if app.fx_page == page {
                Style::new().fg(Color::Black).bg(ACCENT).bold()
            } else {
                Style::new().fg(Color::Gray)
            },
        ));
        spans.push(Span::raw(" "));
    }
    f.render_widget(
        Line::from(spans),
        Rect {
            width: (x - row.x).min(row.width),
            height: 1,
            ..row
        },
    );
}

/// Rows of the sensitivity strip: 0, 0.5, 1.0, 1.5 and 2.0 each get a row to click.
const SENS_ROWS: u16 = 5;

/// Where the frequency panel's parts are, for drawing and for mouse clicks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreqGeom {
    /// The live level columns, one per slice.
    pub levels: Rect,
    /// The sensitivity bars, one per slice, under the levels.
    pub sens: Rect,
    /// The slice in the leftmost column.
    pub first: usize,
}

impl FreqGeom {
    /// Lay out the panel's inside, scrolled so `cursor` shows. `scroll` is the
    /// previous first column. None when there is no room.
    fn new(inner: Rect, cursor: usize, scroll: usize) -> Option<FreqGeom> {
        // Header, levels, axis, sensitivity, info.
        let levels_h = inner
            .height
            .checked_sub(3 + SENS_ROWS)
            .filter(|&h| h >= 2)?;
        let cols = inner.width.checked_sub(2).filter(|&w| w >= 8)?;
        let visible = usize::from(cols).min(SLICES);
        let first = scroll
            .min(cursor)
            .max((cursor + 1).saturating_sub(visible))
            .min(SLICES - visible);
        let levels = Rect::new(inner.x + 1, inner.y + 1, visible as u16, levels_h);
        let sens = Rect {
            y: levels.bottom() + 1,
            height: SENS_ROWS,
            ..levels
        };
        Some(FreqGeom {
            levels,
            sens,
            first,
        })
    }

    /// The slice whose column is at screen column `x`.
    pub fn slice_at(&self, x: u16) -> Option<usize> {
        (self.levels.x..self.levels.right())
            .contains(&x)
            .then(|| self.first + usize::from(x - self.levels.x))
    }

    /// The sensitivity a click on screen row `y` of the strip sets: the bottom row is
    /// off, the top one SENS_MAX.
    pub fn sens_at(&self, y: u16) -> Option<f32> {
        (self.sens.y..self.sens.bottom()).contains(&y).then(|| {
            let from_bottom = f32::from(self.sens.bottom() - 1 - y);
            from_bottom / f32::from(SENS_ROWS - 1) * SENS_MAX
        })
    }
}

fn band_color(band: Band) -> Color {
    match band {
        Band::Bass => Color::Rgb(255, 60, 75),
        Band::Mid => Color::Rgb(255, 160, 60),
        Band::High => Color::Rgb(90, 200, 255),
    }
}

/// The band slice `i` is grouped in.
pub fn band_of(i: usize) -> Band {
    Band::of_slice(i)
}

/// `from` moved toward `to` by `t` (0..1).
fn mix(from: (u8, u8, u8), to: (u8, u8, u8), t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let m = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t) as u8;
    Color::Rgb(m(from.0, to.0), m(from.1, to.1), m(from.2, to.2))
}

/// Axis label for a column whose slice starts at `hz`.
fn axis_label(hz: u32) -> Option<String> {
    match hz {
        100 | 250 | 500 => Some(hz.to_string()),
        _ if hz >= 1_000 && hz.is_multiple_of(1_000) => Some(format!("{}k", hz / 1_000)),
        _ => None,
    }
}

/// The frequency page: a panel across the screen with a tall live level column per
/// 50 Hz slice, and under it each slice's sensitivity.
fn draw_freq_panel(f: &mut Frame, app: &mut App, area: Rect) {
    const BG: Color = Color::Rgb(14, 6, 9);
    f.render_widget(Clear, area);
    let block = rounded()
        .border_style(Style::new().fg(ACCENT))
        .style(Style::new().bg(BG));
    let inner = block.inner(area);
    f.render_widget(block, area);
    app.fx_menu_rect = Some(inner);
    draw_page_tabs(
        f,
        app,
        Rect {
            x: area.x + 1,
            width: area.width.saturating_sub(2),
            height: 1,
            ..area
        },
    );
    app.freq_cursor = app.freq_cursor.min(SLICES - 1);
    let Some(geom) = FreqGeom::new(inner, app.freq_cursor, app.freq_scroll) else {
        return;
    };
    app.freq_scroll = geom.first;
    app.freq_geom = Some(geom);
    f.render_widget(
        FreqView {
            analyzer: &app.analyzer,
            geom,
            cursor: app.freq_cursor,
            selected: app.freq_selection(),
        },
        inner,
    );
}

/// Draws the frequency panel's inside (see `draw_freq_panel`).
struct FreqView<'a> {
    analyzer: &'a Analyzer,
    geom: FreqGeom,
    cursor: usize,
    /// The slices that keys and clicks change; includes the cursor.
    selected: std::ops::RangeInclusive<usize>,
}

impl Widget for FreqView<'_> {
    fn render(self, inner: Rect, buf: &mut Buffer) {
        let FreqView {
            analyzer,
            geom,
            cursor,
            selected,
        } = self;
        let FreqGeom {
            levels,
            sens,
            first,
        } = geom;
        const CURSOR_BG: Color = Color::Rgb(80, 18, 32);
        const SELECTED_BG: Color = Color::Rgb(45, 12, 22);
        const OFF: Color = Color::Rgb(70, 70, 82);

        // Header: the slices that are on, as ranges, and a dot that lights on beats.
        let mut spans = vec![Span::styled(" on ", Style::new().fg(DIM))];
        let mut i = 0;
        while i < SLICES {
            if analyzer.slice_sensitivity(i) == 0.0 {
                i += 1;
                continue;
            }
            let start = i;
            while i < SLICES && analyzer.slice_sensitivity(i) > 0.0 {
                i += 1;
            }
            spans.push(Span::styled(
                format!("{}-{} ", slice_hz(start), slice_hz(i)),
                Style::new().fg(band_color(band_of(start))),
            ));
        }
        if spans.len() == 1 {
            spans.push(Span::styled("nothing ", Style::new().fg(Color::Gray)));
        }
        spans.push(Span::styled("Hz  beat ", Style::new().fg(DIM)));
        let glow = analyzer.pulse();
        spans.push(Span::styled(
            "●",
            Style::new().fg(mix((40, 40, 48), (255, 40, 60), glow)),
        ));
        Line::from(spans).render(Rect { height: 1, ..inner }, buf);

        for col in 0..levels.width {
            let i = first + usize::from(col);
            let x = levels.x + col;
            let v = analyzer.slice_sensitivity(i);
            let on = v > 0.0;
            let here = i == cursor;
            let chosen = selected.contains(&i);
            let color = if on { band_color(band_of(i)) } else { OFF };
            // A slice's own hits flash its level column white.
            let flash = match color {
                Color::Rgb(r, g, b) => mix((r, g, b), (255, 255, 255), analyzer.slice_glow(i)),
                c => c,
            };
            let bg = match (here, chosen) {
                (true, _) => Some(CURSOR_BG),
                (false, true) => Some(SELECTED_BG),
                _ => None,
            };

            // A vertical bar of `eighths`, bottom up, in `rect`'s column x.
            let mut bar = |rect: Rect, eighths: usize, fg: Color| {
                for r in 0..rect.height {
                    let y = rect.bottom() - 1 - r;
                    let filled = eighths.saturating_sub(usize::from(r) * 8).min(8);
                    let cell = &mut buf[(x, y)];
                    cell.set_char(BARS[filled]).set_fg(fg);
                    if let Some(bg) = bg {
                        cell.set_bg(bg);
                    }
                }
            };
            let level = analyzer.slice_levels[i];
            bar(
                levels,
                (level * f32::from(levels.height) * 8.0).round() as usize,
                flash,
            );
            bar(
                sens,
                (v / SENS_MAX * f32::from(SENS_ROWS) * 8.0).round() as usize,
                if chosen && on { Color::White } else { color },
            );
            if !on {
                buf[(x, sens.bottom() - 1)].set_char('·').set_fg(OFF);
            }

            // Axis between the two: a line, band edges, frequency labels.
            let axis = &mut buf[(x, levels.bottom())];
            let edge = i > 0 && band_of(i) != band_of(i - 1);
            let (ch, fg) = match (edge, chosen) {
                (true, _) => ('┼', Color::Gray),
                (false, true) => ('━', ACCENT),
                (false, false) => ('─', Color::Rgb(70, 20, 30)),
            };
            axis.set_char(ch).set_fg(fg);
        }
        // Labels over the axis line, skipping any that would overlap the last one.
        let mut free_from = levels.x;
        for col in 0..levels.width {
            let i = first + usize::from(col);
            let x = levels.x + col;
            let Some(label) = axis_label(slice_hz(i)) else {
                continue;
            };
            let w = label.len() as u16;
            if x < free_from || x + w > levels.right() {
                continue;
            }
            for (k, ch) in label.chars().enumerate() {
                buf[(x + k as u16, levels.bottom())]
                    .set_char(ch)
                    .set_fg(Color::Gray);
            }
            free_from = x + w + 1;
        }
        // The cursor's mark, unless a label is there (its column is highlighted anyway).
        if let Some(col) = cursor
            .checked_sub(first)
            .filter(|&c| c < usize::from(levels.width))
        {
            let cell = &mut buf[(levels.x + col as u16, levels.bottom())];
            if matches!(cell.symbol(), "─" | "━" | "┼") {
                cell.set_char('▲').set_fg(Color::White);
            }
        }

        // Info: the selected slices, then the keys.
        let (lo, hi) = (*selected.start(), *selected.end());
        let fmt = |v: f32| {
            if v == 0.0 {
                "off".to_string()
            } else {
                format!("{v:.1}")
            }
        };
        let (min, max) = selected
            .clone()
            .map(|i| analyzer.slice_sensitivity(i))
            .fold((f32::MAX, 0.0f32), |(a, b), v| (a.min(v), b.max(v)));
        let bands: Vec<&str> = Band::ALL
            .into_iter()
            .filter(|b| b.slices().any(|i| selected.contains(&i)))
            .map(Band::label)
            .collect();
        let mut spans = vec![Span::styled(
            format!(" {}-{} Hz ", slice_hz(lo), slice_hz(hi) + SLICE_HZ),
            Style::new().fg(Color::White).bold(),
        )];
        if hi > lo {
            // Several slices: only they are heard (see `App::solo`).
            spans.extend([
                Span::styled(
                    format!("{} slices ", hi - lo + 1),
                    Style::new().fg(Color::Gray),
                ),
                Span::styled("♪ solo ", Style::new().fg(ACCENT).bold()),
            ]);
        }
        spans.extend([
            Span::styled(
                format!("{} ", bands.join("+")),
                Style::new().fg(band_color(band_of(cursor))),
            ),
            Span::styled(
                if min == max {
                    fmt(min)
                } else {
                    format!("{}-{}", fmt(min), fmt(max))
                },
                Style::new().fg(Color::Gray),
            ),
            Span::styled(
                "   ←→ pick  opt ←→ ×10  shift ←→ select  a band  ↑↓ set  0 off  spc default  c reset all  tab effects",
                Style::new().fg(DIM),
            ),
        ]);
        let info = Line::from(spans);
        info.render(
            Rect {
                y: inner.bottom() - 1,
                height: 1,
                ..inner
            },
            buf,
        );
    }
}

fn draw_hud(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(p) = &app.player else { return };
    let [top, bottom] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);

    // Line 1: title, progress, time, volume.
    let pos = p.position();
    let icon = play_icon(p.paused());
    let title = marquee(&p.title, TITLE_CELLS, title_shown_for(&p.title));
    // What a download just said takes the title's place for a moment.
    let left = match app.notice() {
        Some((msg, error)) => {
            let room = (top.width as usize / 2).max(48);
            let msg: String = msg.chars().take(room).collect();
            let mark = if error { "✗" } else { "↓" };
            Span::styled(format!(" {mark} {msg} "), Style::new().fg(ACCENT).bold())
        }
        None => Span::styled(
            format!(" {icon} {title} "),
            Style::new().fg(Color::White).bold(),
        ),
    };
    let time = Span::styled(
        match p.duration {
            Some(d) => format!(" {} / {} ", fmt_time(pos), fmt_time(d)),
            None => format!(" {} ", fmt_time(pos)),
        },
        Style::new().fg(Color::Gray),
    );
    let vol = Span::styled(
        format!(
            " vol {:>3}% ",
            (app.audio.shared.volume() * 100.0).round() as u32
        ),
        Style::new().fg(DIM),
    );
    let badge = queue_badge(app);
    let badge_w: usize = badge.iter().map(Span::width).sum();
    let bar_w = (top.width as usize)
        .saturating_sub(left.width() + time.width() + vol.width() + badge_w + 1);
    let filled = p
        .duration
        .map_or(0, |d| ((pos / d).clamp(0.0, 1.0) * bar_w as f64) as usize);
    let mut line1 = vec![
        left,
        Span::styled("━".repeat(filled), Style::new().fg(ACCENT)),
        Span::styled("─".repeat(bar_w - filled), Style::new().fg(DIM)),
        time,
        Span::raw(" "),
    ];
    line1.extend(badge);
    line1.push(vol);
    let line1 = Line::from(line1);
    f.render_widget(Paragraph::new(line1), top);

    // Line 2: sync state, beat light, spectrum, preset, effect toggles.
    let hit = app.drive.pulse > 0.35;
    let sync = if app.sync {
        let style = if hit {
            Style::new().fg(Color::Black).bg(ACCENT).bold()
        } else {
            Style::new().fg(ACCENT).bold()
        };
        Span::styled(" SYNC ", style)
    } else {
        Span::styled(" FREE ", Style::new().fg(DIM).add_modifier(Modifier::BOLD))
    };
    let spectrum: String = app
        .analyzer
        .bands
        .iter()
        .map(|v| BARS[((v * 8.0).round() as usize).min(8)])
        .collect();

    let mut spans = vec![
        sync,
        Span::styled(if hit { " ● " } else { " ○ " }, Style::new().fg(ACCENT)),
        Span::styled(spectrum, Style::new().fg(Color::Rgb(255, 110, 110))),
        Span::styled(
            format!("  {} ", PRESETS[app.preset].name),
            Style::new().fg(Color::White).bold(),
        ),
        Span::styled(
            format!("×{:.1}  ", app.effects.intensity),
            Style::new().fg(DIM),
        ),
        Span::styled(
            match app.renderer {
                Renderer::Graphics => format!("{}p {} ", RES_STEPS[app.res], app.graphics_name()),
                Renderer::Blocks => format!("{}×{} blocks ", app.frame_dims.0, app.frame_dims.1),
            },
            Style::new().fg(Color::Gray),
        ),
        Span::styled(
            if app.effects.on_gpu() { "gpu " } else { "cpu " },
            Style::new().fg(DIM),
        ),
    ];
    // Names of the effects that are on, as many as fit before the menu button.
    let button = Span::styled(
        if app.fx_menu {
            format!(" ▸ FX {} ", app.effects.count())
        } else {
            format!(" ◂ FX {} ", app.effects.count())
        },
        if app.fx_menu {
            Style::new().fg(Color::Black).bg(ACCENT).bold()
        } else {
            Style::new()
                .fg(Color::White)
                .bg(Color::Rgb(90, 14, 26))
                .bold()
        },
    );
    let bypass = if app.bypass {
        Span::styled(
            " FX OFF ",
            Style::new().fg(Color::Black).bg(Color::Gray).bold(),
        )
    } else {
        Span::styled(" FX ON ", Style::new().fg(ACCENT).bold())
    };
    let looper = if app.looping {
        Span::styled(" ⟳ LOOP ", Style::new().fg(Color::Black).bg(ACCENT).bold())
    } else {
        Span::styled(" ⟳ LOOP ", Style::new().fg(DIM).bold())
    };
    // Save the video or its audio; while one downloads, its button shows how far it is.
    let saver = |what: download::What, name: &str| match app.download_percent(what) {
        Some(pct) => Span::styled(
            format!(" ↓ {name} {pct}% "),
            Style::new().fg(Color::Black).bg(ACCENT).bold(),
        ),
        None => Span::styled(format!(" ↓ {name} "), Style::new().fg(Color::Gray).bold()),
    };
    // The uploader's channel, when the video's page names one.
    let chan = Span::styled(
        " ◉ CH ",
        if p.channel_url.is_some() {
            Style::new().fg(CHANNEL).bold()
        } else {
            Style::new().fg(DIM).bold()
        },
    );
    let chan_w = chan.width() + 1;
    let save_video = saver(download::What::Video, "VID");
    let save_audio = saver(download::What::Audio, "AUD");
    let (vw, aw) = (save_video.width(), save_audio.width());
    let save_w = vw + 1 + aw + 1;
    let help = Span::styled("? help ", Style::new().fg(DIM));
    // Brightness: click the minus or plus to step it.
    let step_style = Style::new()
        .fg(Color::White)
        .bg(Color::Rgb(40, 40, 48))
        .bold();
    let dimmer = Span::styled(" − ", step_style);
    let level = Span::styled(
        format!(" ☀{:>3}% ", app.brightness),
        if app.brightness == 100 {
            Style::new().fg(DIM)
        } else {
            Style::new().fg(Color::White)
        },
    );
    let brighter = Span::styled(" + ", step_style);
    let light_w = dimmer.width() + level.width() + brighter.width() + 1;
    let room = (bottom.width as usize).saturating_sub(
        spans.iter().map(Span::width).sum::<usize>()
            + light_w
            + chan_w
            + save_w
            + looper.width()
            + 1
            + bypass.width()
            + button.width()
            + help.width()
            + 2,
    );
    let mut names = String::new();
    for fx in app.effects.enabled().into_iter().filter(|_| !app.bypass) {
        let more = if names.is_empty() { 0 } else { 1 };
        if names.len() + more + fx.label().len() + 2 > room {
            names.push_str(" …");
            break;
        }
        if more == 1 {
            names.push(' ');
        }
        names.push_str(fx.label());
    }
    spans.push(Span::styled(names, Style::new().fg(ACCENT)));
    f.render_widget(Paragraph::new(Line::from(spans)), bottom);

    let (hw, xw, fw) = (help.width(), bypass.width(), button.width());
    let (dw, lw, ow) = (dimmer.width(), level.width(), looper.width());
    let bw = (hw + light_w + chan_w + save_w + ow + 1 + xw + 1 + fw) as u16;
    if bottom.width > bw {
        let rect = Rect {
            x: bottom.right() - bw,
            width: bw,
            ..bottom
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                help,
                dimmer,
                level,
                brighter,
                Span::raw(" "),
                chan,
                Span::raw(" "),
                save_video,
                Span::raw(" "),
                save_audio,
                Span::raw(" "),
                looper,
                Span::raw(" "),
                bypass,
                Span::raw(" "),
                button.clone(),
            ])),
            rect,
        );
        app.dimmer_button = Some(Rect {
            x: rect.x + hw as u16,
            width: dw as u16,
            ..bottom
        });
        app.brighter_button = Some(Rect {
            x: rect.x + (hw + dw + lw) as u16,
            width: 3,
            ..bottom
        });
        app.channel_button = Some(Rect {
            x: rect.x + (hw + light_w) as u16,
            width: (chan_w - 1) as u16,
            ..bottom
        });
        app.save_video_button = Some(Rect {
            x: rect.x + (hw + light_w + chan_w) as u16,
            width: vw as u16,
            ..bottom
        });
        app.save_audio_button = Some(Rect {
            x: rect.x + (hw + light_w + chan_w + vw + 1) as u16,
            width: aw as u16,
            ..bottom
        });
        app.loop_button = Some(Rect {
            x: rect.x + (hw + light_w + chan_w + save_w) as u16,
            width: ow as u16,
            ..bottom
        });
        app.bypass_button = Some(Rect {
            x: rect.x + (hw + light_w + chan_w + save_w + ow + 1) as u16,
            width: xw as u16,
            ..bottom
        });
        app.fx_button = Some(Rect {
            x: bottom.right() - fw as u16,
            width: fw as u16,
            ..bottom
        });
    }
}

fn draw_help(f: &mut Frame, playing: bool) {
    let rows: &[(&str, &str)] = if playing {
        &[
            ("space", "pause / resume"),
            ("0", "start the video over"),
            ("n / N", "next / previous video in the queue"),
            ("m", "radio: queue videos like this one"),
            ("z", "shuffle the rest of the queue"),
            ("b / tab", "browse while it keeps playing"),
            (
                "s",
                "toggle sync to the slices on (off = steady fx + random hits)",
            ),
            ("p / P", "next / previous preset"),
            ("e / FX button", "effects menu: pick any of the effects"),
            ("x / FX ON button", "all effects off / on (keeps the picks)"),
            ("l / LOOP button", "loop the video, no gap at the seam"),
            (
                "d / ↓ VID",
                "save the video to ~/Downloads (HUD button too)",
            ),
            ("D / ↓ AUD", "save just the audio to ~/Downloads as mp3"),
            ("y", "copy the link to the video"),
            ("c", "open the video's channel (it keeps playing)"),
            ("o", "like, dislike or save to playlists (needs sign-in)"),
            ("- / + or − +", "picture darker / brighter, 20% to 200%"),
            (
                "  in the menu",
                "↑↓ jk move, space/enter toggle, c clear all",
            ),
            (
                "  tab in the menu",
                "freq panel: ←→ pick (opt ×10), shift ←→ / a select, ↑↓ set",
            ),
            ("[ / ]", "effect intensity down / up"),
            (", / .", "audio delay -10 / +10 ms (bluetooth lag)"),
            ("← / →", "seek -10s / +10s"),
            ("↑ / ↓", "volume up / down"),
            ("r / R", "resolution up / down (graphics renderer)"),
            ("g", "switch pixel graphics / text blocks"),
            ("f", "blurred background around narrow videos on / off"),
            ("h", "hide / show HUD"),
            ("q / esc / bksp", "stop and go back"),
            ("ctrl-c", "quit"),
        ]
    } else {
        &[
            (
                "1-7 / tab",
                "search, home, subscriptions, library, queue, history, settings",
            ),
            ("/ or i", "search (ctrl-t: videos / playlists / channels)"),
            ("enter", "play video / open playlist or channel"),
            (
                "esc / bksp",
                "back out of a playlist / channel (← at left edge)",
            ),
            ("hjkl / arrows", "move in the grid (pgup/pgdn, g/G)"),
            ("c", "open the channel of the selected video"),
            ("r", "radio from the selected video"),
            ("R", "radio from a random video in this list"),
            ("S", "shuffle-play this list"),
            ("a", "add the selected video to the queue"),
            (
                "y",
                "copy the link to the selected video, playlist or channel",
            ),
            ("o", "like, dislike or save the selected video to playlists"),
            ("x", "remove from the queue / forget from history"),
            ("u", "reload this list"),
            ("p", "preview pane on / off (mouse wheel scrolls its text)"),
            ("L", "YouTube account (sign in / out)"),
            ("v", "back to the playing video"),
            ("space / n / N", "pause, next, previous while playing"),
            ("q / esc", "quit"),
        ]
    };
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, v)| {
            Line::from(vec![
                Span::styled(format!("{k:>14}  "), Style::new().fg(ACCENT).bold()),
                Span::styled(*v, Style::new().fg(Color::White)),
            ])
        })
        .collect();
    let rect = centered(f.area(), 68, lines.len() as u16 + 2);
    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines).block(
            rounded()
                .title(" keys ")
                .border_style(Style::new().fg(ACCENT)),
        ),
        rect,
    );
}

fn draw_account(f: &mut Frame, app: &App) {
    let key = |k: &'static str, v: &'static str| {
        Line::from(vec![
            Span::styled(format!("  {k:<4}"), Style::new().fg(ACCENT).bold()),
            Span::styled(v, Style::new().fg(Color::White)),
        ])
    };
    let note = |text: &'static str| Line::styled(text, Style::new().fg(Color::Gray));
    let mut lines = vec![
        Line::from(match &app.signed_in {
            Some(how) => Span::styled(format!("signed in with {how}"), Style::new().fg(CHANNEL)),
            None => Span::styled("not signed in", Style::new().fg(DIM)),
        }),
        Line::raw(""),
    ];
    match app.account_ui {
        Some(AccountUi::Menu) | None => {
            lines.extend([
                key("f", "import a cookies.txt file (recommended)"),
                key("b", "let yt-dlp read a browser's cookies"),
                key("o", "sign out and delete imported cookies"),
                key("esc", "close"),
                Line::raw(""),
                note("Signing in shows your recommendations, subscriptions and"),
                note("library. ytfx never reads browser data unless you pick b."),
                Line::raw(""),
                note("For f: in a browser signed in to YouTube, export cookies"),
                note("from a youtube.com tab with a cookies.txt extension (for"),
                note("example \"Get cookies.txt LOCALLY\"). ytfx keeps only the"),
                note("youtube.com cookies, in a private file in ~/.config/ytfx."),
                Line::raw(""),
                note("YouTube can rate-limit or flag accounts used by tools like"),
                note("yt-dlp; a secondary account is the safer choice."),
            ]);
        }
        Some(AccountUi::Path(ref path)) => {
            lines.extend([
                note("Path of the exported cookies.txt (~ works):"),
                {
                    // Inside the popup's border, after the "> ".
                    let cols = f.area().width.min(66).saturating_sub(4);
                    let mut line = input_line(path, cols.into());
                    line.spans
                        .insert(0, Span::styled("> ", Style::new().fg(ACCENT)));
                    line
                },
                Line::raw(""),
                note("enter import   esc back"),
            ]);
        }
        Some(AccountUi::Browser(sel)) => {
            for (i, b) in BROWSERS.iter().enumerate() {
                let style = if i == sel {
                    Style::new()
                        .fg(Color::White)
                        .bg(Color::Rgb(70, 10, 20))
                        .bold()
                } else {
                    Style::new().fg(Color::Gray)
                };
                lines.push(Line::styled(format!("  {b}"), style));
            }
            lines.extend([
                Line::raw(""),
                note("yt-dlp reads this browser's cookie store every time it"),
                note("runs. On macOS, Chromium browsers (chrome, edge, brave,"),
                note("...) ask for Keychain access to decrypt it; Safari needs"),
                note("Full Disk Access for the terminal; Firefox needs neither."),
                Line::raw(""),
                note("enter choose   j/k move   esc back"),
            ]);
        }
    }
    if let Some((msg, err)) = &app.account_msg {
        lines.push(Line::raw(""));
        let color = if *err { ACCENT } else { CHANNEL };
        lines.push(Line::styled(msg.clone(), Style::new().fg(color)));
    }
    // Lines wrap inside the 64-column interior.
    let rows: usize = lines.iter().map(|l| l.width().max(1).div_ceil(64)).sum();
    let rect = centered(f.area(), 66, rows as u16 + 2);
    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .block(
                rounded()
                    .title(" youtube account ")
                    .border_style(Style::new().fg(ACCENT)),
            ),
        rect,
    );
}

/// The video menu: like, dislike, and the account's playlists with a mark on those
/// that hold the video.
fn draw_video_menu(f: &mut Frame, menu: &VideoMenu, ticks: u64) {
    const WIDTH: u16 = 58;
    let inner = usize::from(WIDTH.min(f.area().width).saturating_sub(2));
    let selected = Style::new().fg(Color::White).bg(SELECTED_BG).bold();
    let note = |text: String| Line::styled(text, Style::new().fg(Color::Gray));
    let spin = SPINNER[(ticks / 2) as usize % SPINNER.len()];
    let mut lines = vec![
        Line::styled(
            truncate(&menu.title, inner),
            Style::new().fg(Color::White).bold(),
        ),
        Line::raw(""),
    ];
    match &menu.page {
        MenuPage::Actions(sel) => {
            for (i, (key, what)) in VIDEO_ACTIONS.iter().enumerate() {
                let row = if i == *sel {
                    selected
                } else {
                    Style::new().fg(Color::Gray)
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("  {key}  "), row.fg(ACCENT).bold()),
                    Span::styled(format!("{what:<w$}", w = inner.saturating_sub(5)), row),
                ]));
            }
            lines.push(Line::raw(""));
            lines.push(note("enter choose   j/k move   esc close".into()));
        }
        MenuPage::Playlists { list, sel, pending } => {
            // As many rows as fit, scrolled to keep the selection in view.
            let room = usize::from(f.area().height).saturating_sub(9).max(1);
            let rows = list.as_deref().unwrap_or_default();
            let first = (sel + 1).saturating_sub(room);
            for (i, p) in rows.iter().enumerate().skip(first).take(room) {
                let row = if i == *sel {
                    selected
                } else {
                    Style::new().fg(Color::Gray)
                };
                let mark = match pending {
                    Some((_, Some(busy))) if *busy == i => spin,
                    _ if p.contains => "✓",
                    _ => " ",
                };
                let privacy = match p.privacy.as_str() {
                    "" => String::new(),
                    privacy => format!(" {privacy} "),
                };
                let name = inner.saturating_sub(6 + privacy.len());
                let title = truncate(&p.title, name);
                let pad = " ".repeat(name.saturating_sub(Span::raw(title.as_str()).width()));
                lines.push(Line::from(vec![
                    Span::styled(format!("  [{mark}] "), row.fg(LIKE)),
                    Span::styled(format!("{title}{pad}"), row),
                    Span::styled(privacy, row.fg(DIM)),
                ]));
            }
            if list.is_none() && pending.is_some() {
                lines.push(note(format!("  {spin} loading your playlists")));
            }
            lines.push(Line::raw(""));
            lines.push(note(match rows.len() > room {
                true => format!("{}/{}   enter add / remove   esc back", sel + 1, rows.len()),
                false => "enter add / remove   j/k move   esc back".into(),
            }));
        }
    }
    if let Some((msg, err)) = &menu.msg {
        let color = if *err { ACCENT } else { CHANNEL };
        lines.push(Line::styled(msg.clone(), Style::new().fg(color)));
    }
    // A message can wrap inside the popup.
    let rows: usize = lines
        .iter()
        .map(|l| l.width().max(1).div_ceil(inner.max(1)))
        .sum();
    let rect = centered(f.area(), WIDTH, rows as u16 + 2);
    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .block(
                rounded()
                    .title(match menu.page {
                        MenuPage::Actions(_) => " video ",
                        MenuPage::Playlists { .. } => " save to playlists ",
                    })
                    .border_style(Style::new().fg(ACCENT)),
            ),
        rect,
    );
}

/// A focused text field: the part around the cursor that fits in `cols`, with a
/// block cursor.
fn input_line(input: &TextInput, cols: usize) -> Line<'_> {
    let (before, at, after) = input.view(cols);
    Line::from(vec![
        Span::raw(before),
        Span::styled(at.unwrap_or(" "), Style::new().fg(Color::Black).bg(ACCENT)),
        Span::raw(after),
    ])
}

fn hints(pairs: &[(&str, &str)]) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (k, v) in pairs {
        spans.push(Span::styled(k.to_string(), Style::new().fg(ACCENT).bold()));
        spans.push(Span::styled(format!(" {v}   "), Style::new().fg(DIM)));
    }
    Line::from(spans)
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

pub fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn fmt_count(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}K", n as f64 / 1e3),
        1_000_000..=999_999_999 => format!("{:.1}M", n as f64 / 1e6),
        _ => format!("{:.1}B", n as f64 / 1e9),
    }
}

/// Draws an RGB frame with '▀': the foreground colour is the top pixel, background the bottom.
struct HalfBlocks<'a> {
    data: &'a [u8],
    w: usize,
    h: usize,
}

impl Widget for HalfBlocks<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let d = self.data;
        let cols = area.width.min(self.w as u16);
        let rows = area.height.min((self.h / 2) as u16);
        for cy in 0..rows {
            let top = cy as usize * 2 * self.w;
            let bottom = top + self.w;
            for cx in 0..cols {
                let t = (top + cx as usize) * 3;
                let b = (bottom + cx as usize) * 3;
                if let Some(cell) = buf.cell_mut((area.x + cx, area.y + cy)) {
                    cell.set_char('▀')
                        .set_fg(Color::Rgb(d[t], d[t + 1], d[t + 2]))
                        .set_bg(Color::Rgb(d[b], d[b + 1], d[b + 2]));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the video menu looks like on an 80x24 screen, as text.
    fn menu_screen(menu: &VideoMenu) -> String {
        use ratatui::{Terminal, backend::TestBackend};
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| draw_video_menu(f, menu, 0)).unwrap();
        let buf = term.backend().buffer();
        let mut out = String::new();
        for y in 0..24 {
            let mut x = 0;
            while x < 80 {
                let symbol = buf[(x, y)].symbol();
                out.push_str(symbol);
                // A wide character also takes the next cell.
                x += Span::raw(symbol).width().max(1) as u16;
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn video_menu_lists_the_actions() {
        let screen = menu_screen(&VideoMenu {
            id: "dQw4w9WgXcQ".into(),
            title: "a video".into(),
            page: MenuPage::Actions(0),
            msg: None,
        });
        for text in ["a video", "l  like", "d  dislike", "p  save to playlists"] {
            assert!(screen.contains(text), "{text:?} missing in\n{screen}");
        }
    }

    #[test]
    fn video_menu_marks_the_playlists_that_hold_the_video() {
        let playlist = |title: &str, contains| crate::innertube::Playlist {
            id: "PL1".into(),
            title: title.into(),
            privacy: "private".into(),
            contains,
        };
        let mut menu = VideoMenu {
            id: "dQw4w9WgXcQ".into(),
            title: "a video".into(),
            page: MenuPage::Playlists {
                list: Some(vec![
                    playlist("Watch later", false),
                    playlist("日本語", true),
                ]),
                sel: 1,
                pending: None,
            },
            msg: Some(("saved to 日本語".into(), false)),
        };
        let screen = menu_screen(&menu);
        assert!(screen.contains("[ ] Watch later"), "{screen}");
        assert!(screen.contains("[✓] 日"), "{screen}");
        assert!(screen.contains("saved to"), "{screen}");
        // Every row of the popup ends at the same border column.
        let ends: Vec<usize> = screen
            .lines()
            .filter(|l| l.contains('│'))
            .map(|l| l.rfind('│').map(|i| Span::raw(&l[..i]).width()).unwrap())
            .collect();
        assert!(
            ends.len() > 4 && ends.iter().all(|&e| e == ends[0]),
            "{screen}"
        );

        menu.page = MenuPage::Playlists {
            list: None,
            sel: 0,
            pending: Some((1, None)),
        };
        assert!(menu_screen(&menu).contains("loading your playlists"));
    }

    #[test]
    fn marquee_leaves_a_title_that_fits_alone() {
        assert_eq!(marquee("short", 10, 99.0), "short");
    }

    #[test]
    fn marquee_moves_a_long_title_around() {
        let title = "abcdefghijklmnop";
        // It stands still first.
        assert_eq!(marquee(title, 8, 0.0), "abcdefgh");
        assert_eq!(marquee(title, 8, MARQUEE_HOLD), "abcdefgh");
        // Then it moves, a cell at a time.
        let at = |cells: f64| marquee(title, 8, MARQUEE_HOLD + (cells + 0.5) / MARQUEE_SPEED);
        assert_eq!(at(3.0), "defghijk");
        // The end runs into the start again.
        assert_eq!(at(12.0), "mnop   ·");
        assert_eq!(at(20.0), "   abcde");
        // And a lap later it is back where it began.
        let lap = (title.len() + 7) as f64;
        assert_eq!(at(lap), "abcdefgh");
    }

    #[test]
    fn marquee_keeps_its_width_with_wide_characters() {
        let title = "日本語のとても長いタイトル";
        for step in 0..200 {
            let shown = marquee(title, 9, step as f64 * 0.1);
            assert_eq!(Span::raw(shown.as_str()).width(), 9, "{shown:?}");
        }
    }

    #[test]
    fn upload_ages() {
        assert_eq!(days_from_civil((1970, 1, 1)), 0);
        assert_eq!(days_from_civil((2024, 10, 31)), 20_027);
        assert_eq!(days_from_civil((2000, 3, 1)), 11_017);
        let d = days_from_civil((2024, 10, 31));
        assert_eq!(age_between(d, d, false), "today");
        assert_eq!(age_between(d, d + 1, false), "1 day ago");
        assert_eq!(age_between(d, d + 15, true), "2w ago");
        assert_eq!(age_between(d, d + 90, false), "3 months ago");
        assert_eq!(age_between(d, d + 800, true), "2y ago");
        assert_eq!(age_between(d + 5, d, true), "today");
    }

    /// The text of screen row `y` of `buf` within `area`.
    fn row(buf: &Buffer, area: Rect, y: u16) -> String {
        (area.x..area.right())
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect()
    }

    #[test]
    fn freq_columns_show_level_and_sensitivity() {
        let mut a = Analyzer::new(48_000);
        a.set_slice_sensitivity(0, SENS_MAX);
        a.set_slice_sensitivity(1, 0.5);
        a.set_slice_sensitivity(2, 0.0);
        a.slice_levels[0] = 1.0;
        a.slice_levels[1] = 0.5;
        // Header, 4 level rows, axis, 5 sensitivity rows, info.
        let inner = Rect::new(1, 1, 30, 12);
        let geom = FreqGeom::new(inner, 1, 0).unwrap();
        assert_eq!(geom.levels, Rect::new(2, 2, 28, 4));
        assert_eq!(geom.sens, Rect::new(2, 7, 28, 5));
        let mut buf = Buffer::empty(inner);
        FreqView {
            analyzer: &a,
            geom,
            cursor: 1,
            selected: 1..=1,
        }
        .render(inner, &mut buf);
        let col = |x: u16, rows: std::ops::Range<u16>| -> String {
            rows.map(|y| buf[(x, y)].symbol().to_string()).collect()
        };
        // Levels top-down: full, half; sensitivity: full, a quarter, off.
        assert_eq!(col(2, 2..6), "████");
        assert_eq!(col(3, 2..6), "  ██");
        assert_eq!(col(2, 7..12), "█████");
        assert_eq!(col(3, 7..12), "   ▂█");
        assert_eq!(col(4, 7..12), "    ·");
        // The axis marks the cursor, the 100 Hz label and the bass / mid edge.
        let axis = row(&buf, inner, 6);
        assert_eq!(axis.chars().take(8).collect::<String>(), " ─▲100┼─");
        assert!(row(&buf, inner, 12).starts_with(" 50-100 Hz bass 0.5"));
    }

    #[test]
    fn freq_header_lists_the_slices_that_are_on() {
        let mut a = Analyzer::new(48_000);
        a.set_slice_sensitivity(20, 1.0);
        let inner = Rect::new(0, 0, 60, 12);
        let geom = FreqGeom::new(inner, 0, 0).unwrap();
        let mut buf = Buffer::empty(inner);
        FreqView {
            analyzer: &a,
            geom,
            cursor: 0,
            selected: 0..=0,
        }
        .render(inner, &mut buf);
        assert!(
            row(&buf, inner, 0).starts_with(" on 0-150 1000-1050 Hz  beat ●"),
            "{}",
            row(&buf, inner, 0)
        );
    }

    #[test]
    fn freq_selection_is_marked_and_summed_up() {
        let mut a = Analyzer::new(48_000);
        a.set_slice_sensitivity(1, 0.4);
        let inner = Rect::new(0, 0, 50, 12);
        let geom = FreqGeom::new(inner, 6, 0).unwrap();
        let mut buf = Buffer::empty(inner);
        FreqView {
            analyzer: &a,
            geom,
            cursor: 6,
            selected: 1..=6,
        }
        .render(inner, &mut buf);
        let axis: String = row(&buf, inner, 5).chars().take(9).collect();
        // Slice 2 is under the 100 label, 5 is the bass / mid edge, 6 the cursor.
        assert_eq!(axis, " ─━100┼▲─");
        let info = row(&buf, inner, 11);
        assert!(
            info.starts_with(" 50-350 Hz 6 slices ♪ solo bass+mid off-1.0"),
            "{info}"
        );
        // Selected columns are shaded, the cursor more.
        assert_eq!(buf[(2, 1)].bg, Color::Rgb(45, 12, 22));
        assert_eq!(buf[(7, 1)].bg, Color::Rgb(80, 18, 32));
        assert_eq!(buf[(8, 1)].bg, Color::Reset);
    }

    #[test]
    fn freq_clicks_map_to_slice_and_value() {
        let inner = Rect::new(0, 0, 40, 14);
        let geom = FreqGeom::new(inner, 0, 0).unwrap();
        assert_eq!(geom.slice_at(geom.levels.x), Some(0));
        assert_eq!(geom.slice_at(geom.levels.x + 7), Some(7));
        assert_eq!(geom.slice_at(geom.levels.right()), None);
        let s = geom.sens;
        assert_eq!(geom.sens_at(s.y), Some(SENS_MAX));
        assert_eq!(geom.sens_at(s.y + 2), Some(1.0));
        assert_eq!(geom.sens_at(s.bottom() - 1), Some(0.0));
        assert_eq!(geom.sens_at(s.bottom()), None);
    }

    #[test]
    fn freq_panel_scrolls_to_the_cursor() {
        let inner = Rect::new(0, 0, 42, 14);
        assert_eq!(FreqGeom::new(inner, 100, 0).unwrap().first, 61);
        assert_eq!(FreqGeom::new(inner, 3, 61).unwrap().first, 3);
        let last = FreqGeom::new(inner, SLICES - 1, 0).unwrap();
        assert_eq!(last.first, SLICES - 40);
        assert_eq!(last.slice_at(last.levels.right() - 1), Some(SLICES - 1));
        // Too small: no panel.
        assert!(FreqGeom::new(Rect::new(0, 0, 42, 9), 0, 0).is_none());
    }
}
