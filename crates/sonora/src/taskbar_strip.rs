//! Native Windows 10 & 11 taskbar mini-player strip, ported from the TaskbarLyrics free-space
//! layout, UI Automation occupancy detector, live hover track card, and symmetric spectrum
//! visualizer — zero WPF/WebView bloat, zero black box, silky 60 FPS cached rendering.
//!
//! Key guarantees:
//! - **Never overlaps Start, Task View, `Links`, centered icons, Argus Monitor, or tray:**
//!   Combines direct Win32 child exclusions (`Start`, `TrayButton`, `TrayDummySearchControl`,
//!   `DynamicContent2`, `TrayNotifyWnd`, `ReBarWindow32` band headers / `Links` toolbar, and
//!   non-Explorer deskbands) with host-inclusive `IUIAutomation` bounds (`NativeTaskbarAutomation.cs`
//!   parity).
//! - **Silky 60 FPS with near-zero CPU:**
//!   Caches persistent GDI DIBs, DCs, fonts, rounded cover art bitmaps, and rasterized lyric alpha
//!   masks. Interpolates karaoke word/line sweeps locally on the strip thread via `Instant` (no
//!   33 ms GPUI wakeups!) and reads `sound::Spectrum::bands()` directly from lock-free atomics.
//! - **Toggleable Live Card & Audio Visualizer:**
//!   - Live Card: rounded cover thumbnail on the strip + floating frosted hover card above the
//!     taskbar with cover art, title, artist, Prev/Play-Pause/Next, interactive seek bar with
//!     timestamps, Like, Repeat, and Open Sonora buttons.
//!   - Visualizer: symmetric centered rounded capsule waveform bars (like TaskbarLyrics's
//!     embedded preview) when lyrics are off/unavailable, plus compact side bars alongside live
//!     karaoke lyrics when both are enabled.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use futures::AsyncReadExt as _;
use gpui::http_client::{AsyncBody, HttpClient};
use gpui::{App, Global, Task};
use i18n::t;
use state::{
    Io, LyricsState, PlaybackState, Repeat, Sonora, TaskbarStripPosition, TaskbarVisualizerColor,
    TaskbarVisualizerStyle,
};
use tokio::sync::mpsc;
use ui::ActiveTheme as _;

/// Decoded square RGBA cover thumbnail shared with the Win32 renderer.
#[derive(Clone)]
struct CoverArt {
    width: u32,
    height: u32,
    rgba: Arc<[u8]>,
}

impl PartialEq for CoverArt {
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && Arc::ptr_eq(&self.rgba, &other.rgba)
    }
}

/// One synced lyric line shared whole with the Win32 strip thread for exact 0 ms timing.
#[derive(Clone, Debug)]
struct StripLyricLine {
    start_secs: f32,
    end_secs: f32,
    text: String,
    words: Arc<[(f32, f32, f32)]>,
}

/// Visual snapshot pushed from GPUI to the native Win32 taskbar strip thread.
#[derive(Clone)]
struct StripSnapshot {
    visible: bool,
    position: TaskbarStripPosition,
    offset_px: i32,
    card_enabled: bool,
    visualizer_enabled: bool,
    visualizer_style: TaskbarVisualizerStyle,
    visualizer_color: TaskbarVisualizerColor,
    visualizer_custom_rgb: (u8, u8, u8),
    playing: bool,
    dark_text: bool,
    accent: (u8, u8, u8),
    /// Fallback text when not showing synced lyrics (loading, instrumental, unavailable, title).
    text: String,
    muted: bool,
    /// Showing a real synced lyric sheet (eligible for exact local 60 FPS line lookup & sweep).
    is_live_lyric: bool,
    /// Whole synced lyric sheet so the Win32 thread flips lines on the exact millisecond.
    lyric_lines: Arc<[StripLyricLine]>,
    /// Track metadata for the hover Live Card.
    title: String,
    artist: String,
    source: String,
    has_track: bool,
    liked: bool,
    repeat_on: bool,
    /// Monotonic anchor when playback position == 0 (drives lyrics, sweep & seek bar at 60 FPS).
    track_start_instant: Option<Instant>,
    position_secs: f32,
    duration_secs: f32,
    cover: Option<CoverArt>,
    spectrum: Option<sound::spectrum::Spectrum>,
}

impl PartialEq for StripSnapshot {
    fn eq(&self, other: &Self) -> bool {
        let pos_drift = (self.position_secs - other.position_secs).abs();
        let anchor_drift = match (self.track_start_instant, other.track_start_instant) {
            (Some(a), Some(b)) => {
                if a >= b {
                    a - b
                } else {
                    b - a
                }
            }
            (None, None) => Duration::ZERO,
            _ => Duration::from_secs(10),
        };
        self.visible == other.visible
            && self.position == other.position
            && self.offset_px == other.offset_px
            && self.card_enabled == other.card_enabled
            && self.visualizer_enabled == other.visualizer_enabled
            && self.visualizer_style == other.visualizer_style
            && self.visualizer_color == other.visualizer_color
            && self.visualizer_custom_rgb == other.visualizer_custom_rgb
            && self.playing == other.playing
            && self.dark_text == other.dark_text
            && self.accent == other.accent
            && self.text == other.text
            && self.muted == other.muted
            && self.is_live_lyric == other.is_live_lyric
            && Arc::ptr_eq(&self.lyric_lines, &other.lyric_lines)
            && self.title == other.title
            && self.artist == other.artist
            && self.source == other.source
            && self.has_track == other.has_track
            && self.liked == other.liked
            && self.repeat_on == other.repeat_on
            && (!self.playing || anchor_drift < Duration::from_millis(80))
            && (self.playing || pos_drift < 0.08)
            && (self.duration_secs - other.duration_secs).abs() < 0.25
            && self.cover == other.cover
            && self.spectrum.is_some() == other.spectrum.is_some()
    }
}

impl Default for StripSnapshot {
    fn default() -> Self {
        Self {
            visible: false,
            position: TaskbarStripPosition::Right,
            offset_px: 0,
            card_enabled: true,
            visualizer_enabled: true,
            visualizer_style: TaskbarVisualizerStyle::Waveform,
            visualizer_color: TaskbarVisualizerColor::White,
            visualizer_custom_rgb: (56, 189, 248),
            playing: false,
            dark_text: false,
            accent: (96, 205, 255),
            text: String::new(),
            muted: true,
            is_live_lyric: false,
            lyric_lines: Arc::from([]),
            title: String::new(),
            artist: String::new(),
            source: String::new(),
            has_track: false,
            liked: false,
            repeat_on: false,
            track_start_instant: None,
            position_secs: 0.,
            duration_secs: 0.,
            cover: None,
            spectrum: None,
        }
    }
}

/// Click action sent from the native Win32 taskbar strip / Live Card back to GPUI.
#[derive(Clone, Copy, Debug)]
enum StripAction {
    Previous,
    Toggle,
    Next,
    ToggleLike,
    ToggleRepeat,
    Seek(f32),
    OpenSettings,
    FocusApp,
}

struct Host {
    shared: Arc<Mutex<StripSnapshot>>,
    last: StripSnapshot,
    cover_url: Option<Arc<str>>,
    cover_art: Option<CoverArt>,
    cover_task: Option<Task<()>>,
    /// Keeps `lyric_lines` allocation stable while on the same lyric sheet.
    cached_sheet_key: (String, usize),
    cached_sheet: Arc<[StripLyricLine]>,
    last_seeks: u64,
    #[cfg(windows)]
    backend: Option<win::StripHandle>,
    _events: Task<()>,
    _sync: Task<()>,
}

impl Global for Host {}

/// Installs the native taskbar mini-player strip watcher.
pub fn install(cx: &mut App) {
    let shared = Arc::new(Mutex::new(StripSnapshot::default()));
    let (tx, mut rx) = mpsc::unbounded_channel::<StripAction>();

    #[cfg(windows)]
    let backend = Some(win::spawn(shared.clone(), tx));
    #[cfg(not(windows))]
    let _ = tx;

    let _events = cx.spawn(async move |cx| {
        while let Some(action) = rx.recv().await {
            cx.update(|cx| {
                let sonora = Sonora::global(cx);
                let playback = sonora.playback.clone();
                let library = sonora.library.clone();
                match action {
                    StripAction::Previous => {
                        playback.update(cx, |playback, cx| playback.previous(cx));
                    }
                    StripAction::Toggle => {
                        playback.update(cx, |playback, cx| playback.toggle_play(cx));
                    }
                    StripAction::Next => {
                        playback.update(cx, |playback, cx| playback.next(cx));
                    }
                    StripAction::ToggleRepeat => {
                        playback.update(cx, |playback, cx| playback.toggle_repeat(cx));
                    }
                    StripAction::Seek(frac) => {
                        playback.update(cx, |playback, cx| playback.seek_fraction(frac, cx));
                    }
                    StripAction::ToggleLike => {
                        if let Some(track) = playback.read(cx).shown_track(cx) {
                            library.update(cx, |library, cx| library.toggle(track, cx));
                        }
                    }
                    StripAction::OpenSettings => {
                        crate::show_window(cx);
                        router::navigate(
                            router::Destination::Settings(router::SettingsPage::PlayerBar),
                            cx,
                        );
                    }
                    StripAction::FocusApp => {
                        crate::show_window(cx);
                    }
                }
            });
        }
    });

    // Gentle drift check (only re-anchors if actual playback clock differs by >= 80 ms);
    // actual line flips & karaoke sweeps run locally at 60 FPS on the Win32 strip thread!
    let _sync = cx.spawn(async move |cx| {
        loop {
            let interval = cx.update(|cx| {
                let sonora = Sonora::global(cx);
                let s = sonora.settings.read(cx);
                let playing = sonora.playback.read(cx).state() == &PlaybackState::Playing;
                match s.taskbar_strip() && playing {
                    true => Duration::from_millis(450),
                    false => Duration::from_millis(1200),
                }
            });
            cx.background_executor().timer(interval).await;
            cx.update(|cx| {
                if cx.try_global::<Host>().is_some() {
                    publish(cx);
                }
            });
        }
    });

    cx.set_global(Host {
        shared,
        last: StripSnapshot::default(),
        cover_url: None,
        cover_art: None,
        cover_task: None,
        cached_sheet_key: (String::new(), 0),
        cached_sheet: Arc::from([]),
        last_seeks: 0,
        #[cfg(windows)]
        backend,
        _events,
        _sync,
    });

    let sonora = Sonora::global(cx);
    let (settings, playback, ticks, lyrics, library) = (
        sonora.settings.clone(),
        sonora.playback.clone(),
        sonora.playback.read(cx).ticks().clone(),
        sonora.lyrics.clone(),
        sonora.library.clone(),
    );
    cx.observe(&settings, |_, cx| publish(cx)).detach();
    cx.observe(&playback, |_, cx| publish(cx)).detach();
    cx.observe(&ticks, |_, cx| publish(cx)).detach();
    cx.observe(&lyrics, |_, cx| publish(cx)).detach();
    cx.observe(&library, |_, cx| publish(cx)).detach();
    cx.observe_global::<ui::Theme>(publish).detach();

    cx.on_app_quit(|cx| {
        #[cfg(windows)]
        if let Some(host) = cx.try_global::<Host>()
            && let Some(backend) = &host.backend
        {
            backend.shutdown();
        }
        async {}
    })
    .detach();

    publish(cx);
}

fn ensure_cover_loaded(cx: &mut App) {
    let sonora = Sonora::global(cx);
    let want_cover = sonora.settings.read(cx).taskbar_strip();
    let url = want_cover
        .then(|| {
            sonora
                .playback
                .read(cx)
                .shown_track(cx)
                .and_then(|track| track.cover)
        })
        .flatten();

    let needs_load = {
        let host = cx.global_mut::<Host>();
        if host.cover_url == url {
            false
        } else {
            host.cover_url = url.clone();
            host.cover_art = None;
            host.cover_task = None;
            true
        }
    };

    if !needs_load {
        return;
    }
    let Some(url) = url else {
        return;
    };
    let http = cx.http_client();
    let io = Io::global(cx);
    let cover_url = url;
    let task = cx.spawn(async move |cx| {
        let loaded = cx
            .background_executor()
            .spawn(load_cover(cover_url.to_string(), http, io))
            .await;
        cx.update(|cx| {
            if cx.try_global::<Host>().is_none() {
                return;
            }
            let host = cx.global_mut::<Host>();
            if host.cover_url.as_ref() != Some(&cover_url) {
                return;
            }
            match loaded {
                Ok(art) => {
                    host.cover_art = Some(art);
                    publish(cx);
                }
                Err(error) => {
                    log::debug!("taskbar strip: cannot load cover: {error:#}");
                }
            }
        });
    });
    cx.global_mut::<Host>().cover_task = Some(task);
}

async fn load_cover(cover: String, http: Arc<dyn HttpClient>, io: Io) -> Result<CoverArt> {
    let fetched = match cover.starts_with("http://") || cover.starts_with("https://") {
        true => {
            let mut response = http
                .get(&cover, AsyncBody::empty(), true)
                .await
                .context("cannot fetch cover")?;
            if !response.status().is_success() {
                bail!("cover returned {}", response.status());
            }
            let mut bytes = Vec::new();
            response
                .body_mut()
                .read_to_end(&mut bytes)
                .await
                .context("cannot read cover")?;
            Some(bytes)
        }
        false => None,
    };

    io.spawn_blocking(move || {
        let bytes = match fetched {
            Some(bytes) => bytes,
            None => {
                let path = cover.strip_prefix("file://").unwrap_or(&cover);
                std::fs::read(path).context("cannot read local cover")?
            }
        };
        let img = image::load_from_memory(&bytes)
            .context("cannot decode cover")?
            .resize_to_fill(96, 96, image::imageops::FilterType::Triangle)
            .into_rgba8();
        let (width, height) = img.dimensions();
        Ok(CoverArt {
            width,
            height,
            rgba: Arc::from(img.into_raw()),
        })
    })
    .await
    .context("cannot decode cover task")?
}

fn publish(cx: &mut App) {
    ensure_cover_loaded(cx);
    let snapshot = build_snapshot(cx);
    let seeks = Sonora::global(cx).playback.read(cx).seeks();
    let changed = {
        let host = cx.global_mut::<Host>();
        let seek_bumped = host.last_seeks != seeks;
        host.last_seeks = seeks;
        if !seek_bumped && host.last == snapshot {
            false
        } else {
            host.last = snapshot.clone();
            if let Ok(mut guard) = host.shared.lock() {
                *guard = snapshot;
            }
            true
        }
    };
    #[cfg(windows)]
    if changed
        && let Some(host) = cx.try_global::<Host>()
        && let Some(backend) = &host.backend
    {
        backend.notify();
    }
    let _ = changed;
}

fn build_snapshot(cx: &mut App) -> StripSnapshot {
    let sonora = Sonora::global(cx);
    let settings = sonora.settings.read(cx);
    let visible = settings.taskbar_strip();
    let position = settings.taskbar_strip_position();
    let offset_px = settings.taskbar_strip_offset();
    let show_lyrics = settings.taskbar_strip_lyrics();
    let card_enabled = settings.taskbar_strip_card();
    let visualizer_enabled = settings.taskbar_strip_visualizer();
    let visualizer_style = settings.taskbar_strip_visualizer_style();
    let visualizer_color = settings.taskbar_strip_visualizer_color();
    let visualizer_custom_rgb =
        parse_hex_rgb(settings.taskbar_strip_visualizer_custom_color()).unwrap_or((56, 189, 248));

    let playback = sonora.playback.read(cx);
    let playing = playback.state() == &PlaybackState::Playing;
    let repeat_on = playback.repeat() != Repeat::Off;
    let (shown_pos, total) = playback.shown_time(cx);
    // Crucial sync fix: `shown_time` returns `self.position` which is event-driven/stale for
    // local tracks! `live_position()` reads Sonora's real-time playback clock directly.
    let pos = match playback.steered(cx).is_some() {
        true => shown_pos,
        false => playback.live_position(),
    };
    let position_secs = pos.as_secs_f32();
    let duration_secs = total.as_secs_f32();
    let now = Instant::now();
    let track_start_instant = playing.then(|| now - pos.min(Duration::from_secs(24 * 3600)));

    let theme = *cx.theme();
    let dark_text = theme.background.l >= 0.5;
    let primary = theme.primary.to_rgb();
    let accent = (
        (primary.r.clamp(0., 1.) * 255.).round() as u8,
        (primary.g.clamp(0., 1.) * 255.).round() as u8,
        (primary.b.clamp(0., 1.) * 255.).round() as u8,
    );

    let shown_track = playback.shown_track(cx);
    let spectrum = (visible && visualizer_enabled && playing)
        .then(|| playback.spectrum(cx))
        .flatten();
    let liked = shown_track
        .as_ref()
        .and_then(|t| t.id.as_ref())
        .is_some_and(|id| sonora.library.read(cx).saved(id));
    let default_name = settings.effective_app_name().to_owned();
    let source = playback
        .fallback_source()
        .unwrap_or(&default_name)
        .to_owned();

    let (title, artist, has_track) = match &shown_track {
        Some(track) => (track.name.clone(), track.artists.to_string(), true),
        None => (
            t!("player-nothing-playing").to_string(),
            String::new(),
            false,
        ),
    };

    let (text, muted, is_live_lyric, lyric_lines) = match &shown_track {
        None => (
            t!("player-nothing-playing").to_string(),
            true,
            false,
            Arc::from([]),
        ),
        Some(track) if !show_lyrics => {
            let label = match track.artists.is_empty() {
                true => track.name.clone(),
                false => format!("{} — {}", track.name, track.artists),
            };
            (label, false, false, Arc::from([]))
        }
        Some(track) => {
            let lyrics = sonora.lyrics.read(cx);
            match lyrics.state() {
                LyricsState::Loading => (
                    t!("taskbar-strip-lyrics-loading").to_string(),
                    true,
                    false,
                    Arc::from([]),
                ),
                LyricsState::Instrumental => (
                    t!("taskbar-strip-instrumental").to_string(),
                    true,
                    false,
                    Arc::from([]),
                ),
                LyricsState::Idle | LyricsState::Missing | LyricsState::Failed(_) => (
                    t!("taskbar-strip-lyrics-unavailable").to_string(),
                    true,
                    false,
                    Arc::from([]),
                ),
                LyricsState::Ready => match lyrics.current().map(|hit| &hit.lyrics) {
                    Some(music::Lyrics::Synced { lines }) if !lines.is_empty() => {
                        let first_text = lines.first().map(|l| l.text.as_str()).unwrap_or("");
                        let sheet_key = (format!("{}|{}", track.name, first_text), lines.len());
                        let cached = {
                            let host = cx.global::<Host>();
                            (host.cached_sheet_key == sheet_key).then(|| host.cached_sheet.clone())
                        };
                        let sheet = match cached {
                            Some(s) => s,
                            None => {
                                let built: Arc<[StripLyricLine]> = lines
                                    .iter()
                                    .enumerate()
                                    .map(|(i, line)| {
                                        let end = line
                                            .end
                                            .or_else(|| lines.get(i + 1).map(|n| n.start))
                                            .unwrap_or_else(|| line.start + Duration::from_secs(4));
                                        StripLyricLine {
                                            start_secs: line.start.as_secs_f32(),
                                            end_secs: end
                                                .as_secs_f32()
                                                .max(line.start.as_secs_f32() + 0.5),
                                            text: line.text.trim().to_owned(),
                                            words: build_word_spans(line),
                                        }
                                    })
                                    .collect();
                                let ret = built.clone();
                                let host = cx.global_mut::<Host>();
                                host.cached_sheet_key = sheet_key;
                                host.cached_sheet = built;
                                ret
                            }
                        };
                        (track.name.clone(), true, true, sheet)
                    }
                    _ => (
                        t!("taskbar-strip-lyrics-unavailable").to_string(),
                        true,
                        false,
                        Arc::from([]),
                    ),
                },
            }
        }
    };

    let cover = visible
        .then(|| cx.global::<Host>().cover_art.clone())
        .flatten();

    StripSnapshot {
        visible,
        position,
        offset_px,
        card_enabled,
        visualizer_enabled,
        visualizer_style,
        visualizer_color,
        visualizer_custom_rgb,
        playing,
        dark_text,
        accent,
        text,
        muted,
        is_live_lyric,
        lyric_lines,
        title,
        artist,
        source,
        has_track,
        liked,
        repeat_on,
        track_start_instant,
        position_secs,
        duration_secs,
        cover,
        spectrum,
    }
}

fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let trimmed = hex.trim();
    let raw = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if raw.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&raw[0..2], 16).ok()?;
    let g = u8::from_str_radix(&raw[2..4], 16).ok()?;
    let b = u8::from_str_radix(&raw[4..6], 16).ok()?;
    Some((r, g, b))
}

/// Converts `LyricsWord` timestamps into normalized `(start_sec, end_sec, end_char_frac)` spans
/// relative to `line.start` so the Win32 strip thread can sweep smoothly without touching `music`.
fn build_word_spans(line: &music::LyricsLine) -> Arc<[(f32, f32, f32)]> {
    let Some(words) = line.words.as_ref().filter(|w| !w.is_empty()) else {
        return Arc::from([]);
    };
    let total_chars: usize = words.iter().map(|w| w.text.chars().count().max(1)).sum();
    if total_chars == 0 {
        return Arc::from([]);
    }
    let mut acc = 0usize;
    let spans: Vec<(f32, f32, f32)> = words
        .iter()
        .map(|word| {
            let start = word.start.saturating_sub(line.start).as_secs_f32();
            let end = word
                .end
                .saturating_sub(line.start)
                .as_secs_f32()
                .max(start + 0.04);
            acc += word.text.chars().count().max(1);
            let end_frac = (acc as f32 / total_chars as f32).clamp(0., 1.);
            (start, end, end_frac)
        })
        .collect();
    Arc::from(spans)
}

#[cfg(any(windows, test))]
fn evaluate_sweep(elapsed_secs: f32, duration_secs: f32, words: &[(f32, f32, f32)]) -> f32 {
    if !words.is_empty() {
        let mut prev_frac = 0f32;
        for &(ws, we, end_frac) in words {
            if elapsed_secs >= we {
                prev_frac = end_frac;
            } else if elapsed_secs > ws {
                let span = (we - ws).max(0.04);
                let t = ((elapsed_secs - ws) / span).clamp(0., 1.);
                return (prev_frac + (end_frac - prev_frac) * t).clamp(0., 1.);
            } else {
                break;
            }
        }
        return prev_frac.clamp(0., 1.);
    }
    (elapsed_secs / duration_secs.max(0.5)).clamp(0., 1.)
}

/// Horizontal interval `[start, end]` in screen pixels (ported from `TaskbarFreeSpaceLayout.cs`).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Interval {
    start: f64,
    end: f64,
}

/// Ported directly from `TaskbarLyrics.App.TaskbarFreeSpaceLayout.TryPlace`.
/// Finds the conflict-free gap closest to `preferred_start` with an explicit safety margin.
#[cfg(any(windows, test))]
fn try_place_free_space(
    taskbar_len: f64,
    requested_len: f64,
    preferred_start: f64,
    occupied: &[Interval],
    safety_gap: f64,
    min_len: f64,
) -> Option<Interval> {
    if !taskbar_len.is_finite()
        || taskbar_len <= 0.
        || !requested_len.is_finite()
        || requested_len <= 0.
        || requested_len < min_len
    {
        return None;
    }

    let mut blocked = Vec::with_capacity(occupied.len());
    for interval in occupied {
        if !interval.start.is_finite()
            || !interval.end.is_finite()
            || interval.end <= interval.start
            || interval.end <= 0.
            || interval.start >= taskbar_len
        {
            continue;
        }
        let s = (interval.start.clamp(0., taskbar_len) - safety_gap).max(0.);
        let e = (interval.end.clamp(0., taskbar_len) + safety_gap).min(taskbar_len);
        if e > s {
            blocked.push(Interval { start: s, end: e });
        }
    }
    blocked.sort_by(|a, b| a.start.total_cmp(&b.start));

    let mut merged: Vec<Interval> = Vec::with_capacity(blocked.len());
    for item in blocked {
        if let Some(last) = merged.last_mut()
            && item.start <= last.end
        {
            last.end = last.end.max(item.end);
        } else {
            merged.push(item);
        }
    }

    let mut best: Option<Interval> = None;
    let mut consider_gap = |start: f64, end: f64| {
        let gap_len = end - start;
        if gap_len < min_len {
            return;
        }
        let len = requested_len.min(gap_len);
        let cand_start = preferred_start.clamp(start, end - len);
        let cand = Interval {
            start: cand_start,
            end: cand_start + len,
        };
        let better = match best {
            None => true,
            Some(prev) => {
                let cmp = if preferred_start < 0. {
                    cand.start.total_cmp(&prev.start)
                } else if preferred_start > taskbar_len {
                    prev.start.total_cmp(&cand.start)
                } else {
                    (cand.start - preferred_start)
                        .abs()
                        .total_cmp(&(prev.start - preferred_start).abs())
                };
                cmp.is_lt() || (cmp.is_eq() && (cand.end - cand.start) > (prev.end - prev.start))
            }
        };
        if better {
            best = Some(cand);
        }
    };

    let mut cursor = 0.;
    for interval in &merged {
        consider_gap(cursor, interval.start);
        cursor = interval.end;
    }
    consider_gap(cursor, taskbar_len);
    best
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use state::{TaskbarStripPosition, TaskbarVisualizerColor, TaskbarVisualizerStyle};
    use tokio::sync::mpsc::UnboundedSender;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
        BLENDFUNCTION, CreateCompatibleDC, CreateDIBSection, CreateFontW, DIB_RGB_COLORS,
        DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject,
        DrawTextW, FONT_CHARSET, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FW_MEDIUM,
        FW_SEMIBOLD, GetDC, GetMonitorInfoW, GetTextExtentPoint32W, HBITMAP, HDC, HFONT, HGDIOBJ,
        MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow, ReleaseDC, SelectObject,
        SetBkColor, SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Accessibility::{
        AutomationElementMode_None, CUIAutomation, IUIAutomation, TreeScope_Children,
        TreeScope_Descendants, TreeScope_Element, UIA_BoundingRectanglePropertyId,
        UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId, UIA_ControlTypePropertyId,
        UIA_HyperlinkControlTypeId, UIA_IsOffscreenPropertyId, UIA_ListItemControlTypeId,
        UIA_MenuItemControlTypeId, UIA_ProcessIdPropertyId, UIA_SplitButtonControlTypeId,
        UIA_TabItemControlTypeId, UIA_TextControlTypeId,
    };
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumChildWindows,
        FindWindowExW, FindWindowW, GWLP_USERDATA, GetClassNameW, GetCursorPos,
        GetForegroundWindow, GetMessageW, GetParent, GetWindowLongPtrW, GetWindowRect,
        GetWindowThreadProcessId, HWND_TOPMOST, IDC_ARROW, IsWindowVisible, KillTimer, LoadCursorW,
        MSG, PostQuitMessage, PostThreadMessageW, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetTimer, SetWindowLongPtrW,
        SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WM_APP,
        WM_DESTROY, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };
    use windows::core::{BOOL, PCWSTR, w};

    use super::{
        CoverArt, Interval, StripAction, StripSnapshot, evaluate_sweep, try_place_free_space,
    };

    const WM_REFRESH: u32 = WM_APP + 1;
    const WM_SHUTDOWN: u32 = WM_APP + 2;
    const TIMER_LAYOUT: usize = 1;
    const TIMER_ANIM: usize = 2;
    const TIMER_CARD: usize = 3;

    const ANIM_MS: f32 = 280.;
    const ANIM_SLIDE_LOGICAL: f32 = 10.;
    const SWEEP_FEATHER_LOGICAL: f32 = 16.;
    const STRIP_WIDTH_LOGICAL: f32 = 340.;
    const MIN_STRIP_LOGICAL: f32 = 110.;
    const SAFETY_GAP_LOGICAL: f32 = 6.;
    const PAD_X_LOGICAL: f32 = 6.;
    const BTN_SIZE_LOGICAL: f32 = 22.;
    const BTN_GAP_LOGICAL: f32 = 1.;
    const COVER_STRIP_LOGICAL: f32 = 26.;
    const COVER_CARD_LOGICAL: f32 = 58.;
    const CARD_W_LOGICAL: f32 = 316.;
    const CARD_PILL_W_LOGICAL: f32 = 36.;
    const CARD_GAP_LOGICAL: f32 = 6.;
    const CARD_H_LOGICAL: f32 = 106.;
    const CARD_MARGIN_LOGICAL: f32 = 8.;
    const CARD_SHOW_DELAY_MS: u128 = 110;
    const CARD_HIDE_DELAY_MS: u128 = 260;

    /// Full symmetric waveform bars when visualizer is solo or lyrics are unavailable.
    const VIS_FULL_BARS: usize = 30;
    /// Compact reactive bars beside live karaoke lyrics.
    const VIS_MINI_BARS: usize = 8;

    /// Cached premultiplied ARGB surface — zero per-frame `CreateDIBSection`/`DeleteObject` churn.
    struct DibSurface {
        dc: HDC,
        bmp: HBITMAP,
        old_bmp: HGDIOBJ,
        bits: *mut u32,
        width: i32,
        height: i32,
    }

    impl DibSurface {
        unsafe fn ensure(slot: &mut Option<Self>, screen_dc: HDC, width: i32, height: i32) {
            let w = width.max(1);
            let h = height.max(1);
            if let Some(existing) = slot.as_ref()
                && existing.width == w
                && existing.height == h
            {
                return;
            }
            *slot = unsafe { Self::create(screen_dc, w, h) };
        }

        unsafe fn create(screen_dc: HDC, width: i32, height: i32) -> Option<Self> {
            unsafe {
                let dc = CreateCompatibleDC(Some(screen_dc));
                let mut bits: *mut c_void = null_mut();
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width,
                        biHeight: -height,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let Ok(bmp) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                else {
                    let _ = DeleteDC(dc);
                    return None;
                };
                let old_bmp = SelectObject(dc, bmp.into());
                Some(Self {
                    dc,
                    bmp,
                    old_bmp,
                    bits: bits as *mut u32,
                    width,
                    height,
                })
            }
        }

        unsafe fn pixels(&mut self) -> &mut [u32] {
            unsafe {
                std::slice::from_raw_parts_mut(self.bits, (self.width * self.height) as usize)
            }
        }
    }

    impl Drop for DibSurface {
        fn drop(&mut self) {
            unsafe {
                SelectObject(self.dc, self.old_bmp);
                let _ = DeleteObject(self.bmp.into());
                let _ = DeleteDC(self.dc);
            }
        }
    }

    /// Cached font pair recreated only when DPI scale changes.
    struct FontCache {
        scale_bits: u32,
        regular: HFONT,
        semibold: HFONT,
        small: HFONT,
        title: HFONT,
    }

    impl FontCache {
        unsafe fn ensure(slot: &mut Option<Self>, scale: f32) {
            let bits = (scale * 100.).round() as u32;
            if slot.as_ref().is_some_and(|f| f.scale_bits == bits) {
                return;
            }
            *slot = Some(unsafe {
                let make = |px: f32, weight: i32| {
                    CreateFontW(
                        -(px * scale).round().max(9.) as i32,
                        0,
                        0,
                        0,
                        weight,
                        0,
                        0,
                        0,
                        FONT_CHARSET(0),
                        FONT_OUTPUT_PRECISION(0),
                        FONT_CLIP_PRECISION(0),
                        ANTIALIASED_QUALITY,
                        0,
                        w!("Segoe UI"),
                    )
                };
                Self {
                    scale_bits: bits,
                    regular: make(13., FW_MEDIUM.0 as i32),
                    semibold: make(13., FW_SEMIBOLD.0 as i32),
                    small: make(11., FW_MEDIUM.0 as i32),
                    title: make(14., FW_SEMIBOLD.0 as i32),
                }
            });
        }
    }

    impl Drop for FontCache {
        fn drop(&mut self) {
            unsafe {
                let _ = DeleteObject(self.regular.into());
                let _ = DeleteObject(self.semibold.into());
                let _ = DeleteObject(self.small.into());
                let _ = DeleteObject(self.title.into());
            }
        }
    }

    /// `(bright_rgb, dim_rgb, sweep_fraction)` for karaoke line sweep tinting.
    type SweepColors = ((u8, u8, u8), (u8, u8, u8), f32);

    /// Cached rasterized luminance mask for one string so 60 FPS karaoke sweep never calls
    /// `DrawTextW` per frame!
    #[derive(Default)]
    struct TextMask {
        text: String,
        width: i32,
        height: i32,
        scale_bits: u32,
        bold: bool,
        rendered_w: f32,
        /// Non-zero `(x, y, alpha)` entries — iterating only inked pixels is ~10× faster!
        ink: Vec<(u16, u16, u8)>,
    }

    impl TextMask {
        #[allow(clippy::too_many_arguments)]
        unsafe fn ensure(
            &mut self,
            screen_dc: HDC,
            scratch: &mut Option<DibSurface>,
            font: HFONT,
            text: &str,
            width: i32,
            height: i32,
            scale_bits: u32,
            bold: bool,
        ) {
            let w = width.max(1);
            let h = height.max(1);
            if self.text == text
                && self.width == w
                && self.height == h
                && self.scale_bits == scale_bits
                && self.bold == bold
            {
                return;
            }
            self.text.clear();
            self.text.push_str(text);
            self.width = w;
            self.height = h;
            self.scale_bits = scale_bits;
            self.bold = bold;
            self.ink.clear();
            self.rendered_w = 1.;
            if text.is_empty() {
                return;
            }
            unsafe {
                DibSurface::ensure(scratch, screen_dc, w, h);
                let Some(surf) = scratch.as_mut() else {
                    return;
                };
                surf.pixels().fill(0);
                let old_font = SelectObject(surf.dc, font.into());
                SetBkColor(surf.dc, COLORREF(0x0000_0000));
                SetBkMode(surf.dc, TRANSPARENT);
                SetTextColor(surf.dc, COLORREF(0x00FF_FFFF));

                let mut wide: Vec<u16> = text.encode_utf16().collect();
                let mut extent = SIZE::default();
                let _ = GetTextExtentPoint32W(surf.dc, &wide, &mut extent);
                self.rendered_w = extent.cx.min(w).max(1) as f32;

                let mut rc = RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                };
                DrawTextW(
                    surf.dc,
                    &mut wide,
                    &mut rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                SelectObject(surf.dc, old_font);

                let src = surf.pixels();
                self.ink.reserve((w * h / 6) as usize);
                for y in 0..h {
                    let row = (y * w) as usize;
                    for x in 0..w {
                        let px = src[row + x as usize];
                        let lum = ((px >> 16) & 0xFF).max((px >> 8) & 0xFF).max(px & 0xFF) as u8;
                        if lum > 4 {
                            self.ink.push((x as u16, y as u16, lum));
                        }
                    }
                }
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn draw(
            &self,
            dst_pixels: &mut [u32],
            dst_stride: i32,
            dst_height: i32,
            dst_x: i32,
            dst_y_base: i32,
            solid_rgb: (u8, u8, u8),
            sweep: Option<SweepColors>,
            feather_px: f32,
            offset_y: i32,
            opacity: f32,
        ) {
            if self.ink.is_empty() || opacity <= 0.01 {
                return;
            }
            let (edge, half) = match sweep {
                Some((_, _, frac)) => (self.rendered_w * frac.clamp(0., 1.), feather_px * 0.5),
                None => (0., 0.),
            };
            let full_op = (opacity - 1.).abs() < 0.005;
            for &(x, y, lum) in &self.ink {
                let dy = dst_y_base + y as i32 + offset_y;
                if dy < 0 || dy >= dst_height {
                    continue;
                }
                let dx = dst_x + x as i32;
                if dx < 0 || dx >= dst_stride {
                    continue;
                }
                let (r, g, b) = match sweep {
                    Some(((br, bg, bb), (dr, dg, db), _)) => {
                        let xf = x as f32;
                        if xf <= edge - half {
                            (br, bg, bb)
                        } else if xf >= edge + half {
                            (dr, dg, db)
                        } else {
                            let mix = 1. - ((xf - (edge - half)) / feather_px).clamp(0., 1.);
                            (
                                (br as f32 * mix + dr as f32 * (1. - mix)).round() as u8,
                                (bg as f32 * mix + dg as f32 * (1. - mix)).round() as u8,
                                (bb as f32 * mix + db as f32 * (1. - mix)).round() as u8,
                            )
                        }
                    }
                    None => solid_rgb,
                };
                let alpha = if full_op {
                    lum
                } else {
                    (lum as f32 * opacity).round().clamp(0., 255.) as u8
                };
                blend_pixel(dst_pixels, dst_stride, dx, dy, r, g, b, alpha);
            }
        }
    }

    /// Cached rounded square cover thumbnail (premultiplied ARGB).
    #[derive(Default)]
    struct RoundedCover {
        source_ptr: usize,
        size: i32,
        radius: i32,
        pixels: Vec<u32>,
    }

    impl RoundedCover {
        fn ensure(&mut self, art: Option<&CoverArt>, size: i32, radius: i32) {
            let s = size.max(1);
            let ptr = art.map(|a| a.rgba.as_ptr() as usize).unwrap_or(0);
            if self.source_ptr == ptr && self.size == s && self.radius == radius {
                return;
            }
            self.source_ptr = ptr;
            self.size = s;
            self.radius = radius;
            self.pixels.clear();
            let Some(art) = art else {
                return;
            };
            let sw = art.width as usize;
            let sh = art.height as usize;
            if sw == 0 || sh == 0 {
                return;
            }
            self.pixels.resize((s * s) as usize, 0);
            let rad = radius.max(0) as f32;
            let sf = s as f32;
            for y in 0..s {
                let sy = ((y as f32 + 0.5) * sh as f32 / sf).floor() as usize;
                let sy = sy.min(sh - 1);
                for x in 0..s {
                    let sx = ((x as f32 + 0.5) * sw as f32 / sf).floor() as usize;
                    let sx = sx.min(sw - 1);
                    let mask = rounded_rect_coverage(x as f32 + 0.5, y as f32 + 0.5, sf, sf, rad);
                    if mask <= 0. {
                        continue;
                    }
                    let idx = (sy * sw + sx) * 4;
                    let r = art.rgba[idx];
                    let g = art.rgba[idx + 1];
                    let b = art.rgba[idx + 2];
                    let a = ((art.rgba[idx + 3] as f32) * mask).round().clamp(0., 255.) as u8;
                    self.pixels[(y * s + x) as usize] = premul(r, g, b, a);
                }
            }
        }

        fn blit(&self, dst: &mut [u32], stride: i32, dst_h: i32, ox: i32, oy: i32) {
            if self.pixels.is_empty() {
                return;
            }
            let s = self.size;
            for y in 0..s {
                let dy = oy + y;
                if dy < 0 || dy >= dst_h {
                    continue;
                }
                let src_row = (y * s) as usize;
                for x in 0..s {
                    let dx = ox + x;
                    if dx < 0 || dx >= stride {
                        continue;
                    }
                    let p = self.pixels[src_row + x as usize];
                    let pa = (p >> 24) & 0xFF;
                    if pa == 0 {
                        continue;
                    }
                    if pa == 255 {
                        dst[(dy * stride + dx) as usize] = p;
                    } else {
                        let a = pa as u8;
                        let r = (((p >> 16) & 0xFF) * 255 / pa) as u8;
                        let g = (((p >> 8) & 0xFF) * 255 / pa) as u8;
                        let b = ((p & 0xFF) * 255 / pa) as u8;
                        blend_pixel(dst, stride, dx, dy, r, g, b, a);
                    }
                }
            }
        }
    }

    /// Snapshot produced by the background MTA UI Automation occupancy scanner.
    #[derive(Clone, Default)]
    struct OccupancyCache {
        shell: usize,
        intervals: Vec<Interval>,
        updated: Option<Instant>,
    }

    pub struct StripHandle {
        thread_id: u32,
        stop_flag: Arc<std::sync::atomic::AtomicBool>,
    }

    impl StripHandle {
        pub fn notify(&self) {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_REFRESH, WPARAM(0), LPARAM(0));
            }
        }

        pub fn shutdown(&self) {
            self.stop_flag
                .store(true, std::sync::atomic::Ordering::Relaxed);
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_SHUTDOWN, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Cached anti-aliased alpha masks rasterized via `resvg` from Sonora's crisp vector SVGs.
    #[derive(Default)]
    struct IconCache {
        entries: std::collections::HashMap<(&'static str, u32), (u32, Vec<u8>)>,
    }

    impl IconCache {
        fn get_or_render(&mut self, name: &'static str, size: u32) -> Option<&(u32, Vec<u8>)> {
            let s = size.clamp(8, 64);
            let key = (name, s);
            if let std::collections::hash_map::Entry::Vacant(e) = self.entries.entry(key) {
                let alpha = render_svg_alpha(name, s)?;
                e.insert((s, alpha));
            }
            self.entries.get(&key)
        }

        #[allow(clippy::too_many_arguments)]
        fn blit(
            &mut self,
            name: &'static str,
            size: u32,
            dst: &mut [u32],
            stride: i32,
            dst_h: i32,
            rc: &RECT,
            rgb: (u8, u8, u8),
            opacity: f32,
        ) {
            let Some((s, alpha)) = self.get_or_render(name, size) else {
                return;
            };
            let s_i = *s as i32;
            let ox = (rc.left + rc.right - s_i) / 2;
            let oy = (rc.top + rc.bottom - s_i) / 2;
            let (r, g, b) = rgb;
            let full = (opacity - 1.).abs() < 0.01;
            for y in 0..s_i {
                let dy = oy + y;
                if dy < 0 || dy >= dst_h {
                    continue;
                }
                let row = (y * s_i) as usize;
                for x in 0..s_i {
                    let a = alpha[row + x as usize];
                    if a == 0 {
                        continue;
                    }
                    let final_a = if full {
                        a
                    } else {
                        (a as f32 * opacity).round().clamp(0., 255.) as u8
                    };
                    if final_a > 0 {
                        blend_pixel(dst, stride, ox + x, dy, r, g, b, final_a);
                    }
                }
            }
        }
    }

    fn render_svg_alpha(name: &'static str, size: u32) -> Option<Vec<u8>> {
        // Prefer crisp Lucide/embedded vector SVGs matching the reference GIF aesthetic.
        let fallback = match name {
            "heart" => Some(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M19 14c1.49-1.46 3-3.21 3-5.5A5.5 5.5 0 0 0 16.5 3c-1.76 0-3 .5-4.5 2-1.5-1.5-2.74-2-4.5-2A5.5 5.5 0 0 0 2 8.5c0 2.3 1.5 4.05 3 5.5l7 7Z"/></svg>"##,
            ),
            "heart-filled" => Some(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="#ffffff" stroke="#ffffff" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="M19 14c1.49-1.46 3-3.21 3-5.5A5.5 5.5 0 0 0 16.5 3c-1.76 0-3 .5-4.5 2-1.5-1.5-2.74-2-4.5-2A5.5 5.5 0 0 0 2 8.5c0 2.3 1.5 4.05 3 5.5l7 7Z"/></svg>"##,
            ),
            "repeat" => Some(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m17 2 4 4-4 4"/><path d="M3 11v-1a4 4 0 0 1 4-4h14"/><path d="m7 22-4-4 4-4"/><path d="M21 13v1a4 4 0 0 1-4 4H3"/></svg>"##,
            ),
            "settings" => Some(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"/><circle cx="12" cy="12" r="3"/></svg>"##,
            ),
            "skip-back" => Some(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="#ffffff" stroke="#ffffff" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><polygon points="19 20 9 12 19 4 19 20"/><line x1="5" x2="5" y1="19" y2="5" stroke-width="2.4"/></svg>"##,
            ),
            "skip-forward" => Some(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="#ffffff" stroke="#ffffff" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><polygon points="5 4 15 12 5 20 5 4"/><line x1="19" x2="19" y1="5" y2="19" stroke-width="2.4"/></svg>"##,
            ),
            "play-filled" => Some(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="#ffffff"><polygon points="6 4 20 12 6 20 6 4"/></svg>"##,
            ),
            "pause-filled" => Some(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="#ffffff"><rect x="6" y="4" width="4.5" height="16" rx="1.4"/><rect x="13.5" y="4" width="4.5" height="16" rx="1.4"/></svg>"##,
            ),
            _ => None,
        };
        let owned;
        let svg = match fallback {
            Some(s) => s,
            None => {
                let bytes = icons::asset(&icons::path(name))?;
                owned = std::str::from_utf8(bytes)
                    .ok()?
                    .replace("currentColor", "#ffffff");
                &owned
            }
        };
        let tree = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default()).ok()?;
        let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size)?;
        let scale = size as f32 / tree.size().width().max(1.0);
        resvg::render(
            &tree,
            resvg::tiny_skia::Transform::from_scale(scale, scale),
            &mut pixmap.as_mut(),
        );
        let data = pixmap.data();
        let mut alpha = Vec::with_capacity((size * size) as usize);
        for chunk in data.as_chunks::<4>().0 {
            alpha.push(chunk[3]);
        }
        Some(alpha)
    }

    struct StripState {
        hwnd: HWND,
        card_hwnd: HWND,
        screen_dc: HDC,
        strip_surface: Option<DibSurface>,
        card_surface: Option<DibSurface>,
        scratch: Option<DibSurface>,
        fonts: Option<FontCache>,
        icons: IconCache,
        curr_mask: TextMask,
        prev_mask: TextMask,
        card_title_mask: TextMask,
        card_artist_mask: TextMask,
        card_source_mask: TextMask,
        card_elapsed_mask: TextMask,
        card_total_mask: TextMask,
        strip_cover: RoundedCover,
        card_cover: RoundedCover,

        shared: Arc<Mutex<StripSnapshot>>,
        occupancy: Arc<Mutex<OccupancyCache>>,
        tx: UnboundedSender<StripAction>,
        last_shell: Option<HWND>,
        last_rect: Option<RECT>,
        last_log_sig: Option<(i32, i32, i32, i32)>,
        hovered_btn: Option<usize>,
        card_hovered_btn: Option<usize>,
        last_snapshot: StripSnapshot,
        prev_text: Option<(String, bool)>,
        anim_start: Option<Instant>,
        anim_running: bool,

        /// Live spectrum handle, smoothed bar levels & slow-falling peak-hold caps.
        listening: Option<sound::spectrum::Listening>,
        vis_bars: [f32; VIS_FULL_BARS],
        vis_peaks: [f32; VIS_FULL_BARS],
        vis_phase: f32,

        /// Hover Live Card visibility state machine.
        card_open: bool,
        card_rect: Option<RECT>,
        hover_enter_at: Option<Instant>,
        hover_leave_at: Option<Instant>,
    }

    impl Drop for StripState {
        fn drop(&mut self) {
            self.listening = None;
            unsafe {
                if !self.screen_dc.0.is_null() {
                    ReleaseDC(None, self.screen_dc);
                }
            }
        }
    }

    struct StripLayout {
        cover_rect: Option<RECT>,
        btns: [RECT; 3],
        content_left: i32,
        content_right: i32,
        mini_vis_left: Option<i32>,
    }

    struct CardLayout {
        main_w: i32,
        pill_x: i32,
        pill_w: i32,
        height: i32,
        cover_rect: RECT,
        prev: RECT,
        toggle: RECT,
        next: RECT,
        seek_bar: RECT,
        like: RECT,
        repeat: RECT,
        open: RECT,
    }

    impl StripState {
        fn scale(&self, shell: HWND) -> f32 {
            let dpi = unsafe { GetDpiForWindow(shell) };
            if dpi > 0 { dpi as f32 / 96. } else { 1. }
        }

        fn strip_layout(
            &self,
            width: i32,
            height: i32,
            scale: f32,
            snapshot: &StripSnapshot,
        ) -> StripLayout {
            let pad = (PAD_X_LOGICAL * scale).round() as i32;
            let gap = (BTN_GAP_LOGICAL * scale).round() as i32;
            let btn = (BTN_SIZE_LOGICAL * scale).round() as i32;
            let mut x = pad;

            let cover_rect = if snapshot.cover.is_some() {
                let cs = (COVER_STRIP_LOGICAL * scale)
                    .round()
                    .clamp(18., (height - 8).max(18) as f32) as i32;
                let top = (height - cs) / 2;
                let rc = RECT {
                    left: x,
                    top,
                    right: x + cs,
                    bottom: top + cs,
                };
                x = rc.right + (6. * scale).round() as i32;
                Some(rc)
            } else {
                None
            };

            let btop = (height - btn) / 2;
            let b0 = RECT {
                left: x,
                top: btop,
                right: x + btn,
                bottom: btop + btn,
            };
            let b1 = RECT {
                left: b0.right + gap,
                top: btop,
                right: b0.right + gap + btn,
                bottom: btop + btn,
            };
            let b2 = RECT {
                left: b1.right + gap,
                top: btop,
                right: b1.right + gap + btn,
                bottom: btop + btn,
            };
            let content_left = b2.right + (7. * scale).round() as i32;
            let right_pad = (6. * scale).round() as i32;
            let full_right = width - right_pad;

            let mini_vis_w = (62. * scale).round() as i32;
            let show_mini_vis = snapshot.visualizer_enabled
                && snapshot.is_live_lyric
                && (full_right - content_left) > (mini_vis_w + (108. * scale).round() as i32);
            let (content_right, mini_vis_left) = if show_mini_vis {
                (
                    full_right - mini_vis_w - (6. * scale).round() as i32,
                    Some(full_right - mini_vis_w),
                )
            } else {
                (full_right, None)
            };

            StripLayout {
                cover_rect,
                btns: [b0, b1, b2],
                content_left,
                content_right,
                mini_vis_left,
            }
        }

        fn card_layout(&self, scale: f32) -> CardLayout {
            let main_w = (CARD_W_LOGICAL * scale).round() as i32;
            let pill_w = (CARD_PILL_W_LOGICAL * scale).round() as i32;
            let gap = (CARD_GAP_LOGICAL * scale).round() as i32;
            let height = (CARD_H_LOGICAL * scale).round() as i32;
            let pad = (12. * scale).round() as i32;
            let cs = (COVER_CARD_LOGICAL * scale).round() as i32;
            let cover_rect = RECT {
                left: pad,
                top: pad,
                right: pad + cs,
                bottom: pad + cs,
            };

            let toggle_s = (32. * scale).round() as i32;
            let side_s = (26. * scale).round() as i32;
            let ctrl_cy = pad + cs / 2;
            let next_r = main_w - pad;
            let next = RECT {
                left: next_r - side_s,
                top: ctrl_cy - side_s / 2,
                right: next_r,
                bottom: ctrl_cy + side_s / 2,
            };
            let toggle = RECT {
                left: next.left - (4. * scale).round() as i32 - toggle_s,
                top: ctrl_cy - toggle_s / 2,
                right: next.left - (4. * scale).round() as i32,
                bottom: ctrl_cy + toggle_s / 2,
            };
            let prev = RECT {
                left: toggle.left - (4. * scale).round() as i32 - side_s,
                top: ctrl_cy - side_s / 2,
                right: toggle.left - (4. * scale).round() as i32,
                bottom: ctrl_cy + side_s / 2,
            };

            let seek_top = height - (26. * scale).round() as i32;
            let seek_bar = RECT {
                left: pad,
                top: seek_top - (6. * scale).round() as i32,
                right: main_w - pad,
                bottom: seek_top + (8. * scale).round() as i32,
            };

            let pill_x = main_w + gap;
            let icon_s = (28. * scale).round() as i32;
            let ix = pill_x + (pill_w - icon_s) / 2;
            let vgap = (height - icon_s * 3) / 4;
            let like = RECT {
                left: ix,
                top: vgap,
                right: ix + icon_s,
                bottom: vgap + icon_s,
            };
            let repeat = RECT {
                left: ix,
                top: like.bottom + vgap,
                right: ix + icon_s,
                bottom: like.bottom + vgap + icon_s,
            };
            let open = RECT {
                left: ix,
                top: repeat.bottom + vgap,
                right: ix + icon_s,
                bottom: repeat.bottom + vgap + icon_s,
            };

            CardLayout {
                main_w,
                pill_x,
                pill_w,
                height,
                cover_rect,
                prev,
                toggle,
                next,
                seek_bar,
                like,
                repeat,
                open,
            }
        }

        fn update_anim_timer(&mut self) {
            let need_vis = self.last_snapshot.visible
                && self.last_snapshot.visualizer_enabled
                && self.last_snapshot.playing
                && self.last_snapshot.spectrum.is_some();
            let need_sweep = self.last_snapshot.visible
                && self.last_snapshot.playing
                && self.last_snapshot.is_live_lyric
                && !self.last_snapshot.lyric_lines.is_empty();
            let need_slide = self.anim_start.is_some();
            let need_card_tick = self.card_open && self.last_snapshot.playing;
            let want_anim = need_vis || need_sweep || need_slide || need_card_tick;

            if need_vis {
                if self.listening.is_none()
                    && let Some(spec) = self.last_snapshot.spectrum.as_ref()
                {
                    self.listening = Some(spec.listen());
                }
            } else {
                self.listening = None;
            }

            if want_anim && !self.anim_running {
                self.anim_running = true;
                unsafe {
                    let _ = SetTimer(Some(self.hwnd), TIMER_ANIM, 16, None);
                }
            } else if !want_anim && self.anim_running {
                self.anim_running = false;
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_ANIM);
                }
            }
        }

        fn sync(&mut self) {
            let snapshot = self
                .shared
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default();

            if !snapshot.visible {
                self.last_rect = None;
                self.last_snapshot = snapshot;
                self.hide_card();
                self.update_anim_timer();
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                return;
            }

            let Some(shell) = find_window(w!("Shell_TrayWnd")) else {
                self.hide_card();
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                return;
            };

            if is_fullscreen_covering(shell) {
                self.hide_card();
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                return;
            }

            self.last_shell = Some(shell);
            let scale = self.scale(shell);
            let mut shell_rect = RECT::default();
            if unsafe { GetWindowRect(shell, &mut shell_rect) }.is_err() {
                return;
            }
            let tb_w = (shell_rect.right - shell_rect.left) as f64;
            let tb_h = (shell_rect.bottom - shell_rect.top).max(24);
            let requested_w = (STRIP_WIDTH_LOGICAL * scale).round() as f64;
            let min_w = (MIN_STRIP_LOGICAL * scale).round() as f64;
            let safety_gap = (SAFETY_GAP_LOGICAL * scale).round() as f64;

            let occupied = {
                let Ok(guard) = self.occupancy.lock() else {
                    return;
                };
                if guard.shell != shell.0 as usize
                    || guard.updated.is_none()
                    || guard.intervals.is_empty()
                {
                    unsafe {
                        let _ = ShowWindow(self.hwnd, SW_HIDE);
                    }
                    return;
                }
                guard.intervals.clone()
            };

            let nudge = (snapshot.offset_px as f64) * (scale as f64);
            let preferred_start = match snapshot.position {
                TaskbarStripPosition::Left => -1.,
                TaskbarStripPosition::Right => tb_w + 1.,
                TaskbarStripPosition::Center => (tb_w - requested_w) * 0.5 + nudge,
            };

            let Some(placement) = try_place_free_space(
                tb_w,
                requested_w,
                preferred_start,
                &occupied,
                safety_gap,
                min_w,
            ) else {
                self.hide_card();
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                return;
            };

            let placed_w = (placement.end - placement.start).round() as i32;
            let raw_left = placement.start.round() as i32 + nudge.round() as i32;
            let clamped_left = raw_left.clamp(0, (tb_w.round() as i32 - placed_w).max(0));

            let target = RECT {
                left: shell_rect.left + clamped_left,
                top: shell_rect.top,
                right: shell_rect.left + clamped_left + placed_w,
                bottom: shell_rect.top + tb_h,
            };

            let sig = (
                target.left,
                target.right,
                occupied.len() as i32,
                shell_rect.right - shell_rect.left,
            );
            if self.last_log_sig != Some(sig) {
                self.last_log_sig = Some(sig);
                let summary: Vec<String> = occupied
                    .iter()
                    .map(|iv| format!("{:.0}-{:.0}", iv.start, iv.end))
                    .collect();
                log::info!(
                    "taskbar strip: placed {}..{} (tb={}x{}, scale={:.2}) avoiding [{}]",
                    target.left - shell_rect.left,
                    target.right - shell_rect.left,
                    shell_rect.right - shell_rect.left,
                    tb_h,
                    scale,
                    summary.join(", ")
                );
            }

            let rect_changed = self.last_rect != Some(target);
            let content_changed = self.last_snapshot != snapshot;

            if content_changed
                && self.last_snapshot.text != snapshot.text
                && !self.last_snapshot.text.is_empty()
            {
                self.prev_text = Some((self.last_snapshot.text.clone(), self.last_snapshot.muted));
                self.anim_start = Some(Instant::now());
            }

            self.last_rect = Some(target);
            self.last_snapshot = snapshot;
            if !self.last_snapshot.card_enabled {
                self.hide_card();
            }
            self.update_anim_timer();

            if rect_changed || content_changed {
                self.paint_strip(&target, scale);
                if self.card_open {
                    self.paint_card(&target, scale);
                }
            } else {
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE,
                    );
                }
            }
        }

        fn current_pos_secs(&self) -> f32 {
            let snap = &self.last_snapshot;
            if snap.playing {
                snap.track_start_instant
                    .map(|s| Instant::now().saturating_duration_since(s).as_secs_f32())
                    .unwrap_or(snap.position_secs)
            } else {
                snap.position_secs
            }
        }

        fn resolve_display_line(&self, snap: &StripSnapshot) -> (String, bool, Option<f32>) {
            if !snap.is_live_lyric || snap.lyric_lines.is_empty() {
                return (snap.text.clone(), snap.muted, None);
            }
            let pos = self.current_pos_secs();
            let idx = snap.lyric_lines.partition_point(|l| l.start_secs <= pos);
            if idx == 0 {
                return (snap.title.clone(), true, None);
            }
            let line = &snap.lyric_lines[idx - 1];
            if line.text.is_empty() {
                return (snap.title.clone(), true, None);
            }
            let span = (line.end_secs - line.start_secs).max(0.5);
            let elapsed = (pos - line.start_secs).max(0.);
            let sweep = evaluate_sweep(elapsed, span, &line.words);
            (line.text.clone(), false, Some(sweep))
        }

        fn sample_visualizer(&mut self) {
            self.vis_phase += 0.14;
            let Some(spec) = self.last_snapshot.spectrum.as_ref() else {
                for i in 0..VIS_FULL_BARS {
                    self.vis_bars[i] *= 0.80;
                    self.vis_peaks[i] = (self.vis_peaks[i] - 0.018).max(self.vis_bars[i]);
                    if self.vis_bars[i] < 0.01 {
                        self.vis_bars[i] = 0.;
                    }
                }
                return;
            };
            let raw = spec.bands();
            if raw.is_empty() {
                return;
            }
            let half = VIS_FULL_BARS / 2;
            for i in 0..VIS_FULL_BARS {
                let dist = if i < half { half - 1 - i } else { i - half };
                let band_idx = (dist * raw.len().min(24) / half.max(1)).min(raw.len() - 1);
                let energy = raw[band_idx].clamp(0., 1.);
                let envelope = 1. - (dist as f32 / half.max(1) as f32).powf(1.8) * 0.42;
                let target = (energy * 1.18 * envelope).clamp(0., 1.);
                let cur = self.vis_bars[i];
                let next = if target > cur {
                    cur + (target - cur) * 0.60
                } else {
                    cur + (target - cur) * 0.20
                };
                self.vis_bars[i] = next;
                if next >= self.vis_peaks[i] {
                    self.vis_peaks[i] = next;
                } else {
                    self.vis_peaks[i] = (self.vis_peaks[i] - 0.015).max(next);
                }
            }
        }

        fn anim_progress(&mut self) -> Option<f32> {
            let start = self.anim_start?;
            let elapsed_ms = start.elapsed().as_secs_f32() * 1000.;
            if elapsed_ms >= ANIM_MS {
                self.anim_start = None;
                self.prev_text = None;
                return None;
            }
            let t = (elapsed_ms / ANIM_MS).clamp(0., 1.);
            Some(1. - (1. - t).powi(3))
        }

        fn paint_strip(&mut self, rect: &RECT, scale: f32) {
            let width = (rect.right - rect.left).max(1);
            let height = (rect.bottom - rect.top).max(1);
            let scale_bits = (scale * 100.).round() as u32;
            let (disp_text, disp_muted, sweep_now) = self.resolve_display_line(&self.last_snapshot);
            if !self.curr_mask.text.is_empty() && self.curr_mask.text != disp_text {
                self.prev_text = Some((self.curr_mask.text.clone(), !self.curr_mask.bold));
                self.anim_start = Some(Instant::now());
            }
            let anim = self.anim_progress();
            if self.last_snapshot.visualizer_enabled {
                self.sample_visualizer();
            }

            let layout = self.strip_layout(width, height, scale, &self.last_snapshot);
            let snapshot = self.last_snapshot.clone();

            unsafe {
                FontCache::ensure(&mut self.fonts, scale);
                DibSurface::ensure(&mut self.strip_surface, self.screen_dc, width, height);
                let (Some(surf), Some(fonts)) = (self.strip_surface.as_mut(), self.fonts.as_ref())
                else {
                    return;
                };
                let font_regular = fonts.regular;
                let font_semibold = fonts.semibold;
                let pixels = surf.pixels();
                // 100% transparent backdrop — matches Taskbar / Argus seamlessly.
                pixels.fill(0);

                let (fg_r, fg_g, fg_b) = match snapshot.dark_text {
                    true => (24u8, 24u8, 28u8),
                    false => (248u8, 248u8, 250u8),
                };
                let (dim_r, dim_g, dim_b) = match snapshot.dark_text {
                    true => (105u8, 108u8, 118u8),
                    false => (150u8, 154u8, 162u8),
                };
                let (ac_r, ac_g, ac_b) = snapshot.accent;

                // Rounded miniature album cover on the left (when Live Card is enabled).
                if let Some(crc) = layout.cover_rect {
                    let cs = crc.right - crc.left;
                    let rad = (5. * scale).round() as i32;
                    self.strip_cover.ensure(snapshot.cover.as_ref(), cs, rad);
                    self.strip_cover
                        .blit(pixels, width, height, crc.left, crc.top);
                }

                // Hover pill behind transport icon.
                if let Some(hovered) = self.hovered_btn
                    && let Some(r) = layout.btns.get(hovered)
                {
                    fill_rounded_rect_aa(
                        pixels,
                        width,
                        height,
                        r,
                        5. * scale,
                        fg_r,
                        fg_g,
                        fg_b,
                        48,
                    );
                }

                let strip_icon_px = (14. * scale).round().max(11.) as u32;
                self.icons.blit(
                    "skip-back",
                    strip_icon_px,
                    pixels,
                    width,
                    height,
                    &layout.btns[0],
                    (fg_r, fg_g, fg_b),
                    0.92,
                );
                match snapshot.playing {
                    true => self.icons.blit(
                        "pause-filled",
                        strip_icon_px,
                        pixels,
                        width,
                        height,
                        &layout.btns[1],
                        (ac_r, ac_g, ac_b),
                        1.0,
                    ),
                    false => self.icons.blit(
                        "play-filled",
                        strip_icon_px,
                        pixels,
                        width,
                        height,
                        &layout.btns[1],
                        (ac_r, ac_g, ac_b),
                        1.0,
                    ),
                }
                self.icons.blit(
                    "skip-forward",
                    strip_icon_px,
                    pixels,
                    width,
                    height,
                    &layout.btns[2],
                    (fg_r, fg_g, fg_b),
                    0.92,
                );

                let content_w = layout.content_right - layout.content_left;
                let show_full_vis =
                    snapshot.visualizer_enabled && !snapshot.is_live_lyric && snapshot.playing;

                if show_full_vis && content_w > (40. * scale).round() as i32 {
                    draw_visualizer(
                        pixels,
                        width,
                        height,
                        layout.content_left,
                        layout.content_right,
                        &self.vis_bars,
                        &self.vis_peaks,
                        self.vis_phase,
                        VIS_FULL_BARS,
                        snapshot.visualizer_style,
                        snapshot.visualizer_color,
                        snapshot.visualizer_custom_rgb,
                        (fg_r, fg_g, fg_b),
                        (ac_r, ac_g, ac_b),
                        scale,
                        1.0,
                    );
                } else if content_w > 12 {
                    let slide = (ANIM_SLIDE_LOGICAL * scale).round();
                    let feather = (SWEEP_FEATHER_LOGICAL * scale).max(8.);

                    if let (Some(progress), Some((old_text, old_muted))) =
                        (anim, self.prev_text.as_ref())
                    {
                        let old_font = if *old_muted {
                            font_regular
                        } else {
                            font_semibold
                        };
                        self.prev_mask.ensure(
                            self.screen_dc,
                            &mut self.scratch,
                            old_font,
                            old_text,
                            content_w,
                            height,
                            scale_bits,
                            !*old_muted,
                        );
                        let (or, og, ob) = if *old_muted {
                            (dim_r, dim_g, dim_b)
                        } else {
                            (fg_r, fg_g, fg_b)
                        };
                        self.prev_mask.draw(
                            pixels,
                            width,
                            height,
                            layout.content_left,
                            0,
                            (or, og, ob),
                            None,
                            0.,
                            (-slide * progress).round() as i32,
                            (1. - progress).clamp(0., 1.),
                        );

                        let new_font = if disp_muted {
                            font_regular
                        } else {
                            font_semibold
                        };
                        self.curr_mask.ensure(
                            self.screen_dc,
                            &mut self.scratch,
                            new_font,
                            &disp_text,
                            content_w,
                            height,
                            scale_bits,
                            !disp_muted,
                        );
                        let sweep_colors =
                            sweep_now.map(|frac| ((fg_r, fg_g, fg_b), (dim_r, dim_g, dim_b), frac));
                        self.curr_mask.draw(
                            pixels,
                            width,
                            height,
                            layout.content_left,
                            0,
                            if disp_muted {
                                (dim_r, dim_g, dim_b)
                            } else {
                                (fg_r, fg_g, fg_b)
                            },
                            sweep_colors,
                            feather,
                            (slide * (1. - progress)).round() as i32,
                            progress.clamp(0., 1.),
                        );
                    } else if !disp_text.is_empty() {
                        let font = if disp_muted {
                            font_regular
                        } else {
                            font_semibold
                        };
                        self.curr_mask.ensure(
                            self.screen_dc,
                            &mut self.scratch,
                            font,
                            &disp_text,
                            content_w,
                            height,
                            scale_bits,
                            !disp_muted,
                        );
                        let sweep_colors =
                            sweep_now.map(|frac| ((fg_r, fg_g, fg_b), (dim_r, dim_g, dim_b), frac));
                        self.curr_mask.draw(
                            pixels,
                            width,
                            height,
                            layout.content_left,
                            0,
                            if disp_muted {
                                (dim_r, dim_g, dim_b)
                            } else {
                                (fg_r, fg_g, fg_b)
                            },
                            sweep_colors,
                            feather,
                            0,
                            1.,
                        );
                    }
                }

                // Compact side visualizer bars alongside live karaoke lyrics.
                if let Some(vis_left) = layout.mini_vis_left {
                    draw_visualizer(
                        pixels,
                        width,
                        height,
                        vis_left,
                        width - (6. * scale).round() as i32,
                        &self.vis_bars,
                        &self.vis_peaks,
                        self.vis_phase,
                        VIS_MINI_BARS,
                        snapshot.visualizer_style,
                        snapshot.visualizer_color,
                        snapshot.visualizer_custom_rgb,
                        (fg_r, fg_g, fg_b),
                        (ac_r, ac_g, ac_b),
                        scale,
                        0.92,
                    );
                }

                let dst_pt = POINT {
                    x: rect.left,
                    y: rect.top,
                };
                let src_pt = POINT { x: 0, y: 0 };
                let sz = SIZE {
                    cx: width,
                    cy: height,
                };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = UpdateLayeredWindow(
                    self.hwnd,
                    Some(self.screen_dc),
                    Some(&dst_pt),
                    Some(&sz),
                    Some(surf.dc),
                    Some(&src_pt),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE,
                );
            }
        }

        fn show_card(&mut self) {
            if !self.last_snapshot.card_enabled || !self.last_snapshot.has_track {
                return;
            }
            let Some(strip_rc) = self.last_rect else {
                return;
            };
            let scale = self.last_shell.map(|s| self.scale(s)).unwrap_or(1.);
            self.card_open = true;
            self.paint_card(&strip_rc, scale);
            self.update_anim_timer();
        }

        fn hide_card(&mut self) {
            if !self.card_open && self.card_rect.is_none() {
                return;
            }
            self.card_open = false;
            self.card_rect = None;
            self.card_hovered_btn = None;
            self.hover_enter_at = None;
            self.hover_leave_at = None;
            self.update_anim_timer();
            unsafe {
                let _ = ShowWindow(self.card_hwnd, SW_HIDE);
            }
        }

        fn paint_card(&mut self, strip_rc: &RECT, scale: f32) {
            let cl = self.card_layout(scale);
            let total_w = cl.pill_x + cl.pill_w;
            let total_h = cl.height;
            let scale_bits = (scale * 100.).round() as u32;
            let margin = (CARD_MARGIN_LOGICAL * scale).round() as i32;

            // Clamp horizontally inside the taskbar monitor so the card never clips off-screen.
            let mut left = strip_rc.left;
            let mut top = strip_rc.top - total_h - margin;
            unsafe {
                let shell = self.last_shell.unwrap_or(self.hwnd);
                let monitor = MonitorFromWindow(shell, MONITOR_DEFAULTTOPRIMARY);
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(monitor, &mut mi).as_bool() {
                    if left + total_w > mi.rcMonitor.right - margin {
                        left = mi.rcMonitor.right - margin - total_w;
                    }
                    if left < mi.rcMonitor.left + margin {
                        left = mi.rcMonitor.left + margin;
                    }
                    if top < mi.rcMonitor.top + margin {
                        top = strip_rc.bottom + margin;
                    }
                }
            }
            self.card_rect = Some(RECT {
                left,
                top,
                right: left + total_w,
                bottom: top + total_h,
            });

            let snap = self.last_snapshot.clone();
            let pos_secs = if snap.playing {
                snap.track_start_instant
                    .map(|s| Instant::now().saturating_duration_since(s).as_secs_f32())
                    .unwrap_or(snap.position_secs)
            } else {
                snap.position_secs
            }
            .clamp(0., snap.duration_secs.max(0.));
            let progress = if snap.duration_secs > 0.1 {
                (pos_secs / snap.duration_secs).clamp(0., 1.)
            } else {
                0.
            };
            let elapsed_str = format_time(pos_secs);
            let total_str = format_time(snap.duration_secs);

            unsafe {
                FontCache::ensure(&mut self.fonts, scale);
                DibSurface::ensure(&mut self.card_surface, self.screen_dc, total_w, total_h);
                let (Some(surf), Some(fonts)) = (self.card_surface.as_mut(), self.fonts.as_ref())
                else {
                    return;
                };
                let font_title = fonts.title;
                let font_regular = fonts.regular;
                let font_small = fonts.small;
                let pixels = surf.pixels();
                pixels.fill(0);

                let (bg_r, bg_g, bg_b, bg_a) = match snap.dark_text {
                    true => (244u8, 245u8, 248u8, 238u8),
                    false => (36u8, 38u8, 44u8, 234u8),
                };
                let (bd_r, bd_g, bd_b, bd_a) = match snap.dark_text {
                    true => (0u8, 0u8, 0u8, 26u8),
                    false => (255u8, 255u8, 255u8, 32u8),
                };
                let (fg_r, fg_g, fg_b) = match snap.dark_text {
                    true => (22u8, 24u8, 28u8),
                    false => (248u8, 248u8, 252u8),
                };
                let (dim_r, dim_g, dim_b) = match snap.dark_text {
                    true => (98u8, 102u8, 114u8),
                    false => (170u8, 174u8, 184u8),
                };
                let (ac_r, ac_g, ac_b) = snap.accent;
                let rad = 12. * scale;

                let main_rc = RECT {
                    left: 0,
                    top: 0,
                    right: cl.main_w,
                    bottom: total_h,
                };
                let pill_rc = RECT {
                    left: cl.pill_x,
                    top: 0,
                    right: cl.pill_x + cl.pill_w,
                    bottom: total_h,
                };
                fill_rounded_rect_aa(
                    pixels, total_w, total_h, &main_rc, rad, bg_r, bg_g, bg_b, bg_a,
                );
                stroke_rounded_rect_aa(
                    pixels, total_w, total_h, &main_rc, rad, bd_r, bd_g, bd_b, bd_a,
                );
                fill_rounded_rect_aa(
                    pixels, total_w, total_h, &pill_rc, rad, bg_r, bg_g, bg_b, bg_a,
                );
                stroke_rounded_rect_aa(
                    pixels, total_w, total_h, &pill_rc, rad, bd_r, bd_g, bd_b, bd_a,
                );

                // Cover art thumbnail
                let cs = cl.cover_rect.right - cl.cover_rect.left;
                self.card_cover
                    .ensure(snap.cover.as_ref(), cs, (8. * scale).round() as i32);
                if self.card_cover.pixels.is_empty() {
                    fill_rounded_rect_aa(
                        pixels,
                        total_w,
                        total_h,
                        &cl.cover_rect,
                        8. * scale,
                        ac_r,
                        ac_g,
                        ac_b,
                        90,
                    );
                } else {
                    self.card_cover.blit(
                        pixels,
                        total_w,
                        total_h,
                        cl.cover_rect.left,
                        cl.cover_rect.top,
                    );
                }

                // Track info text
                let info_x = cl.cover_rect.right + (10. * scale).round() as i32;
                let info_w = (cl.prev.left - info_x - (6. * scale).round() as i32).max(20);
                let line_h = (20. * scale).round() as i32;
                let title_y = cl.cover_rect.top + (1. * scale).round() as i32;
                let artist_y = title_y + line_h - (2. * scale).round() as i32;
                let source_y = artist_y + line_h - (3. * scale).round() as i32;

                self.card_title_mask.ensure(
                    self.screen_dc,
                    &mut self.scratch,
                    font_title,
                    &snap.title,
                    info_w,
                    line_h,
                    scale_bits,
                    true,
                );
                self.card_title_mask.draw(
                    pixels,
                    total_w,
                    total_h,
                    info_x,
                    title_y,
                    (fg_r, fg_g, fg_b),
                    None,
                    0.,
                    0,
                    1.,
                );

                self.card_artist_mask.ensure(
                    self.screen_dc,
                    &mut self.scratch,
                    font_regular,
                    &snap.artist,
                    info_w,
                    line_h,
                    scale_bits,
                    false,
                );
                self.card_artist_mask.draw(
                    pixels,
                    total_w,
                    total_h,
                    info_x,
                    artist_y,
                    (dim_r, dim_g, dim_b),
                    None,
                    0.,
                    0,
                    1.,
                );

                // Tiny accent dot + source name
                let dot_r = 3.2 * scale;
                fill_circle_aa(
                    pixels,
                    total_w,
                    total_h,
                    info_x as f32 + dot_r,
                    source_y as f32 + line_h as f32 * 0.5,
                    dot_r,
                    ac_r,
                    ac_g,
                    ac_b,
                    235,
                );
                let src_x = info_x + (11. * scale).round() as i32;
                self.card_source_mask.ensure(
                    self.screen_dc,
                    &mut self.scratch,
                    font_small,
                    &snap.source,
                    (info_w - 11).max(16),
                    line_h,
                    scale_bits,
                    false,
                );
                self.card_source_mask.draw(
                    pixels,
                    total_w,
                    total_h,
                    src_x,
                    source_y,
                    (dim_r, dim_g, dim_b),
                    None,
                    0.,
                    0,
                    0.9,
                );

                // Main card playback buttons
                if self.card_hovered_btn == Some(0) {
                    fill_rounded_rect_aa(
                        pixels,
                        total_w,
                        total_h,
                        &cl.prev,
                        6. * scale,
                        fg_r,
                        fg_g,
                        fg_b,
                        42,
                    );
                }
                if self.card_hovered_btn == Some(2) {
                    fill_rounded_rect_aa(
                        pixels,
                        total_w,
                        total_h,
                        &cl.next,
                        6. * scale,
                        fg_r,
                        fg_g,
                        fg_b,
                        42,
                    );
                }
                let tcx = (cl.toggle.left + cl.toggle.right) as f32 * 0.5;
                let tcy = (cl.toggle.top + cl.toggle.bottom) as f32 * 0.5;
                let tr = (cl.toggle.right - cl.toggle.left) as f32 * 0.5;
                let (circ_r, circ_g, circ_b) = match snap.dark_text {
                    true => (26u8, 28u8, 34u8),
                    false => (246u8, 246u8, 250u8),
                };
                let (ic_r, ic_g, ic_b) = match snap.dark_text {
                    true => (250u8, 250u8, 252u8),
                    false => (28u8, 30u8, 36u8),
                };
                let card_ctrl_px = (16. * scale).round().max(13.) as u32;
                let card_toggle_px = (15. * scale).round().max(12.) as u32;
                fill_circle_aa(
                    pixels, total_w, total_h, tcx, tcy, tr, circ_r, circ_g, circ_b, 255,
                );
                self.icons.blit(
                    "skip-back",
                    card_ctrl_px,
                    pixels,
                    total_w,
                    total_h,
                    &cl.prev,
                    (fg_r, fg_g, fg_b),
                    0.94,
                );
                match snap.playing {
                    true => self.icons.blit(
                        "pause-filled",
                        card_toggle_px,
                        pixels,
                        total_w,
                        total_h,
                        &cl.toggle,
                        (ic_r, ic_g, ic_b),
                        1.0,
                    ),
                    false => self.icons.blit(
                        "play-filled",
                        card_toggle_px,
                        pixels,
                        total_w,
                        total_h,
                        &cl.toggle,
                        (ic_r, ic_g, ic_b),
                        1.0,
                    ),
                }
                self.icons.blit(
                    "skip-forward",
                    card_ctrl_px,
                    pixels,
                    total_w,
                    total_h,
                    &cl.next,
                    (fg_r, fg_g, fg_b),
                    0.94,
                );

                // Interactive seek progress bar
                let track_h = (3.5 * scale).round().max(3.) as i32;
                let track_y = (cl.seek_bar.top + cl.seek_bar.bottom) / 2 - track_h / 2;
                let track_rc = RECT {
                    left: cl.seek_bar.left,
                    top: track_y,
                    right: cl.seek_bar.right,
                    bottom: track_y + track_h,
                };
                fill_rounded_rect_aa(
                    pixels,
                    total_w,
                    total_h,
                    &track_rc,
                    track_h as f32 * 0.5,
                    fg_r,
                    fg_g,
                    fg_b,
                    52,
                );
                let fill_w = ((track_rc.right - track_rc.left) as f32 * progress).round() as i32;
                if fill_w > 0 {
                    let fill_rc = RECT {
                        left: track_rc.left,
                        top: track_rc.top,
                        right: (track_rc.left + fill_w).min(track_rc.right),
                        bottom: track_rc.bottom,
                    };
                    fill_rounded_rect_aa(
                        pixels,
                        total_w,
                        total_h,
                        &fill_rc,
                        track_h as f32 * 0.5,
                        fg_r,
                        fg_g,
                        fg_b,
                        240,
                    );
                }
                let knob_x = track_rc.left as f32 + fill_w as f32;
                let knob_y = (track_rc.top + track_rc.bottom) as f32 * 0.5;
                fill_circle_aa(
                    pixels,
                    total_w,
                    total_h,
                    knob_x,
                    knob_y,
                    4.5 * scale,
                    fg_r,
                    fg_g,
                    fg_b,
                    255,
                );

                // Timestamps below seek bar
                let time_h = (15. * scale).round() as i32;
                let time_y = track_rc.bottom + (3. * scale).round() as i32;
                let time_w = (46. * scale).round() as i32;
                self.card_elapsed_mask.ensure(
                    self.screen_dc,
                    &mut self.scratch,
                    font_small,
                    &elapsed_str,
                    time_w,
                    time_h,
                    scale_bits,
                    false,
                );
                self.card_elapsed_mask.draw(
                    pixels,
                    total_w,
                    total_h,
                    track_rc.left,
                    time_y,
                    (dim_r, dim_g, dim_b),
                    None,
                    0.,
                    0,
                    0.95,
                );
                self.card_total_mask.ensure(
                    self.screen_dc,
                    &mut self.scratch,
                    font_small,
                    &total_str,
                    time_w,
                    time_h,
                    scale_bits,
                    false,
                );
                let right_tx = track_rc.right - self.card_total_mask.rendered_w.round() as i32;
                self.card_total_mask.draw(
                    pixels,
                    total_w,
                    total_h,
                    right_tx,
                    time_y,
                    (dim_r, dim_g, dim_b),
                    None,
                    0.,
                    0,
                    0.95,
                );

                // Right vertical action pill (Like, Repeat, Open Sonora)
                for (idx, rc) in [(3usize, &cl.like), (4, &cl.repeat), (5, &cl.open)] {
                    if self.card_hovered_btn == Some(idx) {
                        fill_rounded_rect_aa(
                            pixels,
                            total_w,
                            total_h,
                            rc,
                            6. * scale,
                            fg_r,
                            fg_g,
                            fg_b,
                            42,
                        );
                    }
                }
                let pill_icon_px = (17. * scale).round().max(13.) as u32;
                let (heart_name, heart_rgb) = match snap.liked {
                    true => ("heart-filled", (235u8, 68u8, 92u8)),
                    false => ("heart", (dim_r, dim_g, dim_b)),
                };
                self.icons.blit(
                    heart_name,
                    pill_icon_px,
                    pixels,
                    total_w,
                    total_h,
                    &cl.like,
                    heart_rgb,
                    0.96,
                );
                let rep_rgb = match snap.repeat_on {
                    true => (ac_r, ac_g, ac_b),
                    false => (dim_r, dim_g, dim_b),
                };
                self.icons.blit(
                    "repeat",
                    pill_icon_px,
                    pixels,
                    total_w,
                    total_h,
                    &cl.repeat,
                    rep_rgb,
                    0.96,
                );
                self.icons.blit(
                    "settings",
                    pill_icon_px,
                    pixels,
                    total_w,
                    total_h,
                    &cl.open,
                    (fg_r, fg_g, fg_b),
                    0.92,
                );

                let dst_pt = POINT { x: left, y: top };
                let src_pt = POINT { x: 0, y: 0 };
                let sz = SIZE {
                    cx: total_w,
                    cy: total_h,
                };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let _ = ShowWindow(self.card_hwnd, SW_SHOWNOACTIVATE);
                let _ = UpdateLayeredWindow(
                    self.card_hwnd,
                    Some(self.screen_dc),
                    Some(&dst_pt),
                    Some(&sz),
                    Some(surf.dc),
                    Some(&src_pt),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
                let _ = SetWindowPos(
                    self.card_hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE,
                );
            }
        }

        fn poll_hover_card(&mut self) {
            if !self.last_snapshot.card_enabled || !self.last_snapshot.has_track {
                self.hide_card();
                return;
            }
            let mut pt = POINT::default();
            if unsafe { GetCursorPos(&mut pt) }.is_err() {
                return;
            }
            let inside_strip = self.last_rect.is_some_and(|r| {
                pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
            });
            let inside_card = self.card_rect.is_some_and(|r| {
                pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
            });

            let now = Instant::now();
            if inside_strip || inside_card {
                self.hover_leave_at = None;
                if !self.card_open {
                    let entered = self.hover_enter_at.get_or_insert(now);
                    if now.duration_since(*entered).as_millis() >= CARD_SHOW_DELAY_MS {
                        self.show_card();
                    }
                }
            } else {
                self.hover_enter_at = None;
                if self.card_open {
                    let left = self.hover_leave_at.get_or_insert(now);
                    if now.duration_since(*left).as_millis() >= CARD_HIDE_DELAY_MS {
                        self.hide_card();
                    }
                }
            }
        }
    }

    fn format_time(secs: f32) -> String {
        let s = secs.max(0.).floor() as u32;
        format!("{}:{:02}", s / 60, s % 60)
    }

    fn rounded_rect_coverage(px: f32, py: f32, w: f32, h: f32, r: f32) -> f32 {
        let hw = w * 0.5;
        let hh = h * 0.5;
        let rad = r.min(hw).min(hh).max(0.);
        let qx = (px - hw).abs() - (hw - rad);
        let qy = (py - hh).abs() - (hh - rad);
        let dist = qx.max(0.).hypot(qy.max(0.)) + qx.max(qy).min(0.) - rad;
        (0.5 - dist).clamp(0., 1.)
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_rounded_rect_aa(
        buf: &mut [u32],
        stride: i32,
        height: i32,
        r: &RECT,
        radius: f32,
        cr: u8,
        cg: u8,
        cb: u8,
        ca: u8,
    ) {
        let w = (r.right - r.left) as f32;
        let h = (r.bottom - r.top) as f32;
        if w <= 0. || h <= 0. {
            return;
        }
        for y in r.top.max(0)..r.bottom.min(height) {
            for x in r.left.max(0)..r.right.min(stride) {
                let cov = rounded_rect_coverage(
                    (x - r.left) as f32 + 0.5,
                    (y - r.top) as f32 + 0.5,
                    w,
                    h,
                    radius,
                );
                if cov > 0. {
                    let a = (ca as f32 * cov).round() as u8;
                    if a > 0 {
                        blend_pixel(buf, stride, x, y, cr, cg, cb, a);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_rounded_rect_aa(
        buf: &mut [u32],
        stride: i32,
        height: i32,
        r: &RECT,
        radius: f32,
        cr: u8,
        cg: u8,
        cb: u8,
        ca: u8,
    ) {
        let w = (r.right - r.left) as f32;
        let h = (r.bottom - r.top) as f32;
        let hw = w * 0.5;
        let hh = h * 0.5;
        let rad = radius.min(hw).min(hh).max(0.);
        for y in r.top.max(0)..r.bottom.min(height) {
            for x in r.left.max(0)..r.right.min(stride) {
                let qx = ((x - r.left) as f32 + 0.5 - hw).abs() - (hw - rad);
                let qy = ((y - r.top) as f32 + 0.5 - hh).abs() - (hh - rad);
                let dist = qx.max(0.).hypot(qy.max(0.)) + qx.max(qy).min(0.) - rad;
                let ring = (1. - (dist + 0.5).abs()).clamp(0., 1.);
                if ring > 0. {
                    let a = (ca as f32 * ring).round() as u8;
                    if a > 0 {
                        blend_pixel(buf, stride, x, y, cr, cg, cb, a);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_circle_aa(
        buf: &mut [u32],
        stride: i32,
        height: i32,
        cx: f32,
        cy: f32,
        radius: f32,
        cr: u8,
        cg: u8,
        cb: u8,
        ca: u8,
    ) {
        let x0 = (cx - radius - 1.).floor().max(0.) as i32;
        let x1 = (cx + radius + 1.).ceil().min(stride as f32) as i32;
        let y0 = (cy - radius - 1.).floor().max(0.) as i32;
        let y1 = (cy + radius + 1.).ceil().min(height as f32) as i32;
        for y in y0..y1 {
            for x in x0..x1 {
                let dist = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy) - radius;
                let cov = (0.5 - dist).clamp(0., 1.);
                if cov > 0. {
                    let a = (ca as f32 * cov).round() as u8;
                    if a > 0 {
                        blend_pixel(buf, stride, x, y, cr, cg, cb, a);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn vis_color_at(
        color: TaskbarVisualizerColor,
        custom_rgb: (u8, u8, u8),
        pos_frac: f32,
        level: f32,
        fg_rgb: (u8, u8, u8),
        accent_rgb: (u8, u8, u8),
    ) -> (u8, u8, u8) {
        let mix_rgb = |a: (u8, u8, u8), b: (u8, u8, u8), t: f32| {
            let t = t.clamp(0., 1.);
            (
                (a.0 as f32 * (1. - t) + b.0 as f32 * t).round() as u8,
                (a.1 as f32 * (1. - t) + b.1 as f32 * t).round() as u8,
                (a.2 as f32 * (1. - t) + b.2 as f32 * t).round() as u8,
            )
        };
        match color {
            TaskbarVisualizerColor::White => mix_rgb(fg_rgb, (255, 255, 255), level * 0.4),
            TaskbarVisualizerColor::Accent => mix_rgb(accent_rgb, fg_rgb, level * 0.25),
            TaskbarVisualizerColor::Gradient => {
                if pos_frac < 0.5 {
                    mix_rgb((64, 210, 255), (168, 108, 255), pos_frac * 2.)
                } else {
                    mix_rgb((168, 108, 255), (255, 96, 152), (pos_frac - 0.5) * 2.)
                }
            }
            TaskbarVisualizerColor::Cyan => mix_rgb((46, 196, 240), (160, 240, 255), level * 0.45),
            TaskbarVisualizerColor::Coral => mix_rgb((255, 112, 92), (255, 192, 128), level * 0.45),
            TaskbarVisualizerColor::Mint => mix_rgb((52, 224, 160), (168, 255, 216), level * 0.45),
            TaskbarVisualizerColor::Custom => mix_rgb(custom_rgb, (255, 255, 255), level * 0.22),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_visualizer(
        buf: &mut [u32],
        stride: i32,
        height: i32,
        left: i32,
        right: i32,
        bars: &[f32; VIS_FULL_BARS],
        peaks: &[f32; VIS_FULL_BARS],
        phase: f32,
        count: usize,
        style: TaskbarVisualizerStyle,
        color: TaskbarVisualizerColor,
        custom_rgb: (u8, u8, u8),
        fg_rgb: (u8, u8, u8),
        accent_rgb: (u8, u8, u8),
        scale: f32,
        opacity: f32,
    ) {
        let span = (right - left).max(0);
        if span <= 4 || count == 0 {
            return;
        }
        let step = span as f32 / count as f32;
        let alpha_base = (232. * opacity).round().clamp(0., 255.) as u8;
        let idx_for = |i: usize| -> usize {
            if count == bars.len() {
                i
            } else {
                let start = bars.len() / 5;
                (start + i * (bars.len() * 3 / 5) / count.max(1)).min(bars.len() - 1)
            }
        };
        let sample = |i: usize| -> f32 { bars[idx_for(i)].clamp(0., 1.) };
        let sample_peak = |i: usize| -> f32 { peaks[idx_for(i)].clamp(0., 1.) };

        match style {
            // 1. Symmetric center-blooming rounded capsules (matches TaskbarLyrics GIF).
            TaskbarVisualizerStyle::Waveform => {
                let bar_w = (2.6 * scale).clamp(2., (step * 0.52).max(2.));
                let max_h = (height as f32 - 12. * scale).max(6.);
                let min_h = (3.0 * scale).max(2.5);
                let cy = height as f32 * 0.5;
                for i in 0..count {
                    let lv = sample(i);
                    let bh = min_h + lv * (max_h - min_h);
                    let cx = left as f32 + (i as f32 + 0.5) * step;
                    let rc = RECT {
                        left: (cx - bar_w * 0.5).floor() as i32,
                        top: (cy - bh * 0.5).floor() as i32,
                        right: (cx + bar_w * 0.5).ceil() as i32,
                        bottom: (cy + bh * 0.5).ceil() as i32,
                    };
                    let (r, g, b) = vis_color_at(
                        color,
                        custom_rgb,
                        i as f32 / count.max(1) as f32,
                        lv,
                        fg_rgb,
                        accent_rgb,
                    );
                    fill_rounded_rect_aa(
                        buf,
                        stride,
                        height,
                        &rc,
                        bar_w * 0.5,
                        r,
                        g,
                        b,
                        alpha_base,
                    );
                }
            }
            // 2. Classic bottom-up segmented LED equalizer with bright falling peak-hold caps!
            TaskbarVisualizerStyle::Bars => {
                let bar_w = (step * 0.68).clamp(3., 7. * scale);
                let bottom = height as f32 - 6. * scale;
                let max_h = (height as f32 - 12. * scale).max(8.);
                let seg_h = (3.0 * scale).max(2.5);
                let seg_gap = (2.0 * scale).max(1.5);
                let seg_step = seg_h + seg_gap;
                let max_segs = ((max_h / seg_step).floor() as usize).max(3);
                for i in 0..count {
                    let lv = sample(i);
                    let pk = sample_peak(i);
                    let lit = ((lv * max_segs as f32).ceil() as usize)
                        .max(1)
                        .min(max_segs);
                    let cx = left as f32 + (i as f32 + 0.5) * step;
                    let x0 = (cx - bar_w * 0.5).floor() as i32;
                    let x1 = (cx + bar_w * 0.5).ceil() as i32;
                    for s in 0..lit {
                        let y1 = (bottom - s as f32 * seg_step).round() as i32;
                        let y0 = (y1 as f32 - seg_h).round() as i32;
                        let seg_frac = s as f32 / max_segs as f32;
                        let (r, g, b) = vis_color_at(
                            color,
                            custom_rgb,
                            i as f32 / count.max(1) as f32,
                            seg_frac,
                            fg_rgb,
                            accent_rgb,
                        );
                        let rc = RECT {
                            left: x0,
                            top: y0,
                            right: x1,
                            bottom: y1,
                        };
                        fill_rounded_rect_aa(
                            buf,
                            stride,
                            height,
                            &rc,
                            1. * scale,
                            r,
                            g,
                            b,
                            alpha_base,
                        );
                    }
                    // Floating peak-hold cap
                    let pk_s = ((pk * max_segs as f32).floor() as usize).min(max_segs - 1);
                    let py1 = (bottom - pk_s as f32 * seg_step).round() as i32;
                    let py0 = (py1 as f32 - (seg_h * 0.7).max(2.)).round() as i32;
                    let prc = RECT {
                        left: x0,
                        top: py0,
                        right: x1,
                        bottom: py1,
                    };
                    fill_rounded_rect_aa(
                        buf,
                        stride,
                        height,
                        &prc,
                        1. * scale,
                        255,
                        255,
                        255,
                        alpha_base,
                    );
                }
            }
            // 3. Stacked LED Dot Matrix — columns of crisp glowing orbs rising from floor!
            TaskbarVisualizerStyle::Dots => {
                let rad = (step * 0.24).clamp(1.7, 2.5 * scale);
                let bottom = height as f32 - 7. * scale;
                let max_h = (height as f32 - 13. * scale).max(8.);
                let pitch = (rad * 2. + 2.6 * scale).max(4.5);
                let max_rows = ((max_h / pitch).floor() as usize).max(3);
                for i in 0..count {
                    let lv = sample(i);
                    let pk = sample_peak(i);
                    let lit = ((lv * max_rows as f32).round() as usize)
                        .max(1)
                        .min(max_rows);
                    let pk_row = ((pk * max_rows as f32).floor() as usize).min(max_rows - 1);
                    let cx = left as f32 + (i as f32 + 0.5) * step;
                    for row in 0..max_rows {
                        let cy = bottom - row as f32 * pitch;
                        let frac = row as f32 / max_rows as f32;
                        let (r, g, b) = vis_color_at(
                            color,
                            custom_rgb,
                            i as f32 / count.max(1) as f32,
                            frac,
                            fg_rgb,
                            accent_rgb,
                        );
                        if row < lit {
                            fill_circle_aa(buf, stride, height, cx, cy, rad, r, g, b, alpha_base);
                        } else if row == pk_row && pk > 0.12 {
                            fill_circle_aa(
                                buf,
                                stride,
                                height,
                                cx,
                                cy,
                                rad * 0.9,
                                255,
                                255,
                                255,
                                (alpha_base as f32 * 0.85) as u8,
                            );
                        } else {
                            fill_circle_aa(
                                buf,
                                stride,
                                height,
                                cx,
                                cy,
                                rad * 0.55,
                                r,
                                g,
                                b,
                                (alpha_base as f32 * 0.16) as u8,
                            );
                        }
                    }
                }
            }
            // 4. Smooth continuous glowing oscilloscope ribbon with soft translucent fill!
            TaskbarVisualizerStyle::Line => {
                let cy = height as f32 * 0.54;
                let bottom = height as f32 - 5. * scale;
                let amp = (height as f32 * 0.42 - 3. * scale).max(5.);
                let thick = (1.8 * scale).max(1.4);
                let energy: f32 = (0..count).map(&sample).sum::<f32>() / count.max(1) as f32;
                let amp_eff = amp * (0.28 + energy * 1.15).clamp(0.28, 1.0);
                for x in left.max(0)..right.min(stride) {
                    let frac = (x - left) as f32 / span.max(1) as f32;
                    let fidx = frac * (count.saturating_sub(1)) as f32;
                    let i0 = fidx.floor() as usize;
                    let i1 = (i0 + 1).min(count.saturating_sub(1));
                    let t = fidx - i0 as f32;
                    let lv = sample(i0) * (1. - t) + sample(i1) * t;
                    let edge_fade = (frac * std::f32::consts::PI).sin().clamp(0., 1.);
                    let wave = (frac * std::f32::consts::PI * 5.0 - phase).sin() * 0.65
                        + (frac * std::f32::consts::PI * 11.0 + phase * 1.4).sin() * 0.35;
                    let wave_y = cy - wave * (0.35 + lv * 0.9) * amp_eff * edge_fade;
                    let (r, g, b) = vis_color_at(color, custom_rgb, frac, lv, fg_rgb, accent_rgb);
                    // Soft translucent area fill beneath curve
                    let fy0 = wave_y.ceil().max(0.) as i32;
                    let fy1 = bottom.floor().min((height - 1) as f32) as i32;
                    if fy1 > fy0 {
                        let fh = (fy1 - fy0).max(1) as f32;
                        for y in fy0..=fy1 {
                            let a = ((1. - (y - fy0) as f32 / fh) * 0.30 * alpha_base as f32) as u8;
                            if a > 0 {
                                blend_pixel(buf, stride, x, y, r, g, b, a);
                            }
                        }
                    }
                    // Bright crisp glowing curve stroke
                    let y0 = (wave_y - thick).floor() as i32;
                    let y1 = (wave_y + thick).ceil() as i32;
                    for y in y0.max(0)..=y1.min(height - 1) {
                        let d = (y as f32 + 0.5 - wave_y).abs();
                        let cov = (1. - d / (thick + 0.6)).clamp(0., 1.);
                        if cov > 0. {
                            blend_pixel(
                                buf,
                                stride,
                                x,
                                y,
                                r,
                                g,
                                b,
                                (cov * alpha_base as f32) as u8,
                            );
                        }
                    }
                }
            }
        }
    }

    fn premul(r: u8, g: u8, b: u8, a: u8) -> u32 {
        let af = a as u32;
        let pr = (r as u32 * af + 127) / 255;
        let pg = (g as u32 * af + 127) / 255;
        let pb = (b as u32 * af + 127) / 255;
        (af << 24) | (pr << 16) | (pg << 8) | pb
    }

    #[allow(clippy::too_many_arguments)]
    fn blend_pixel(buf: &mut [u32], stride: i32, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
        if x < 0 || y < 0 || x >= stride {
            return;
        }
        let idx = (y * stride + x) as usize;
        if idx >= buf.len() {
            return;
        }
        let dst = buf[idx];
        let da = ((dst >> 24) & 0xFF) as f32 / 255.;
        if da <= 0. {
            buf[idx] = premul(r, g, b, a);
            return;
        }
        let sa = a as f32 / 255.;
        let out_a = sa + da * (1. - sa);
        if out_a <= 0. {
            buf[idx] = 0;
            return;
        }
        // Premultiplied over blend.
        let dr = ((dst >> 16) & 0xFF) as f32;
        let dg = ((dst >> 8) & 0xFF) as f32;
        let db = (dst & 0xFF) as f32;
        let inv = 1. - sa;
        let out_r = (r as f32 * sa + dr * inv).round().clamp(0., 255.) as u32;
        let out_g = (g as f32 * sa + dg * inv).round().clamp(0., 255.) as u32;
        let out_b = (b as f32 * sa + db * inv).round().clamp(0., 255.) as u32;
        let out_au = (out_a * 255.).round().clamp(0., 255.) as u32;
        buf[idx] = (out_au << 24) | (out_r << 16) | (out_g << 8) | out_b;
    }

    fn find_window(class: PCWSTR) -> Option<HWND> {
        unsafe {
            FindWindowW(class, None)
                .ok()
                .filter(|hwnd| !hwnd.0.is_null())
        }
    }

    unsafe fn window_class(hwnd: HWND) -> String {
        let mut buf = [0u16; 96];
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        if len > 0 {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    }

    fn is_fullscreen_covering(shell: HWND) -> bool {
        unsafe {
            let fg = GetForegroundWindow();
            if fg.0.is_null() || fg == shell {
                return false;
            }
            let monitor = MonitorFromWindow(shell, MONITOR_DEFAULTTOPRIMARY);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(monitor, &mut mi).as_bool() {
                return false;
            }
            let mut fg_rect = RECT::default();
            if GetWindowRect(fg, &mut fg_rect).is_err() {
                return false;
            }
            fg_rect.left <= mi.rcMonitor.left
                && fg_rect.top <= mi.rcMonitor.top
                && fg_rect.right >= mi.rcMonitor.right
                && fg_rect.bottom >= mi.rcMonitor.bottom
        }
    }

    /// Background MTA worker querying Explorer's taskbar UI Automation tree + direct Win32
    /// child window rects so Start, Task View, `Links`, centered icons, Argus Monitor, and
    /// system tray icons are ALWAYS blocked.
    fn spawn_occupancy_worker(
        occupancy: Arc<Mutex<OccupancyCache>>,
        stop_flag: Arc<std::sync::atomic::AtomicBool>,
        notify_tid: u32,
    ) {
        thread::Builder::new()
            .name("sonora-taskbar-uia".to_owned())
            .spawn(move || unsafe {
                if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                    return;
                }
                let automation: Option<IUIAutomation> =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
                let mut last_intervals: Vec<Interval> = Vec::new();
                while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Some(shell) = find_window(w!("Shell_TrayWnd")) {
                        let mut shell_rect = RECT::default();
                        if GetWindowRect(shell, &mut shell_rect).is_ok()
                            && shell_rect.right > shell_rect.left
                        {
                            let intervals =
                                read_occupied_bounds(automation.as_ref(), shell, &shell_rect);
                            if !intervals.is_empty() {
                                let changed = intervals != last_intervals;
                                if changed {
                                    last_intervals.clone_from(&intervals);
                                }
                                if let Ok(mut cache) = occupancy.lock() {
                                    cache.shell = shell.0 as usize;
                                    cache.intervals = intervals;
                                    cache.updated = Some(Instant::now());
                                }
                                if changed {
                                    let _ = PostThreadMessageW(
                                        notify_tid,
                                        WM_REFRESH,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(850));
                }
                CoUninitialize();
            })
            .ok();
    }

    unsafe fn read_occupied_bounds(
        automation: Option<&IUIAutomation>,
        shell: HWND,
        shell_rect: &RECT,
    ) -> Vec<Interval> {
        unsafe {
            let mut owner_pid: u32 = 0;
            GetWindowThreadProcessId(shell, Some(&mut owner_pid));
            let origin = shell_rect.left as f64;
            let bar_w = (shell_rect.right - shell_rect.left) as f64;
            let dpi = GetDpiForWindow(shell);
            let scale = if dpi > 0 { dpi as f64 / 96. } else { 1. };
            let mut out: Vec<Interval> = Vec::new();

            let push_range = |out: &mut Vec<Interval>, left: f64, right: f64| {
                let s = (left - origin).clamp(0., bar_w);
                let e = (right - origin).clamp(0., bar_w);
                if e > s && (e - s) < bar_w * 0.85 {
                    out.push(Interval { start: s, end: e });
                }
            };
            let push_rect = |out: &mut Vec<Interval>, rc: &RECT| {
                if rc.right <= rc.left || rc.bottom <= rc.top {
                    return;
                }
                if rc.bottom <= shell_rect.top || rc.top >= shell_rect.bottom {
                    return;
                }
                push_range(out, rc.left as f64, rc.right as f64);
            };

            // 1. Direct Win32 guaranteed exclusions (NEVER miss Start, Task View, Tray, Argus,
            //    or Windows 10 ReBarWindow32 band headers such as `|| Links >>`).
            let rebar = FindWindowExW(Some(shell), None, w!("ReBarWindow32"), None)
                .ok()
                .filter(|h| !h.0.is_null());

            struct EnumCtx<'a> {
                owner_pid: u32,
                rebar: Option<HWND>,
                scale: f64,
                shell_rect: RECT,
                origin: f64,
                bar_w: f64,
                out: &'a mut Vec<Interval>,
            }
            unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
                unsafe {
                    if !IsWindowVisible(hwnd).as_bool() {
                        return BOOL(1);
                    }
                    let ctx = &mut *(lparam.0 as *mut EnumCtx<'_>);
                    let mut rc = RECT::default();
                    if GetWindowRect(hwnd, &mut rc).is_err()
                        || rc.right <= rc.left
                        || rc.bottom <= ctx.shell_rect.top
                        || rc.top >= ctx.shell_rect.bottom
                    {
                        return BOOL(1);
                    }
                    let push = |out: &mut Vec<Interval>, l: f64, r: f64| {
                        let s = (l - ctx.origin).clamp(0., ctx.bar_w);
                        let e = (r - ctx.origin).clamp(0., ctx.bar_w);
                        if e > s && (e - s) < ctx.bar_w * 0.85 {
                            out.push(Interval { start: s, end: e });
                        }
                    };

                    let cls = window_class(hwnd);
                    let mut pid = 0u32;
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));

                    // Non-Explorer deskbands (e.g. Argus Monitor / TrafficMonitor)
                    if pid != 0 && pid != ctx.owner_pid {
                        push(ctx.out, rc.left as f64, rc.right as f64);
                        return BOOL(1);
                    }

                    // Always reserve core Explorer controls by class name.
                    if matches!(
                        cls.as_str(),
                        "Start"
                            | "TrayButton"
                            | "TrayDummySearchControl"
                            | "DynamicContent2"
                            | "TrayNotifyWnd"
                            | "Button"
                    ) {
                        push(ctx.out, rc.left as f64, rc.right as f64);
                        return BOOL(1);
                    }

                    // Windows 10 `Links` / Quick Launch / Address toolbars docked in ReBarWindow32:
                    // ReBarWindow32 draws the gripper (`||`) and title (`"Links"`) immediately to
                    // the LEFT of its child ToolbarWindow32 HWND!
                    if cls == "ToolbarWindow32"
                        && ctx.rebar.is_some_and(|rb| GetParent(hwnd).ok() == Some(rb))
                    {
                        let header_left = rc.left as f64 - 46. * ctx.scale;
                        let tb_w = (rc.right - rc.left) as f64;
                        if tb_w <= 180. * ctx.scale {
                            push(ctx.out, header_left, rc.right as f64 + 8. * ctx.scale);
                        } else {
                            // Wide toolbar (e.g. dragged right while centering icons): always
                            // block the gripper + "Links" title + chevron `>>` on its left edge.
                            push(ctx.out, header_left, rc.left as f64 + 28. * ctx.scale);
                        }
                    }

                    BOOL(1)
                }
            }
            let mut ctx = EnumCtx {
                owner_pid,
                rebar,
                scale,
                shell_rect: *shell_rect,
                origin,
                bar_w,
                out: &mut out,
            };
            let _ = EnumChildWindows(
                Some(shell),
                Some(enum_cb),
                LPARAM(&mut ctx as *mut _ as isize),
            );

            // 2. Host-inclusive UI Automation query (exact parity with NativeTaskbarAutomation.cs:
            //    checks every immediate Explorer child *itself* AND all its interactive descendants).
            if let (Some(automation), true) = (automation, owner_pid != 0)
                && let Ok(root) = automation.ElementFromHandle(shell)
                && let Ok(owner_cond) = automation.CreatePropertyCondition(
                    UIA_ProcessIdPropertyId,
                    &VARIANT::from(owner_pid as i32),
                )
                && let Ok(visible_cond) = automation
                    .CreatePropertyCondition(UIA_IsOffscreenPropertyId, &VARIANT::from(false))
            {
                let interactive_types = [
                    UIA_ButtonControlTypeId,
                    UIA_CheckBoxControlTypeId,
                    UIA_MenuItemControlTypeId,
                    UIA_ListItemControlTypeId,
                    UIA_SplitButtonControlTypeId,
                    UIA_TabItemControlTypeId,
                    UIA_HyperlinkControlTypeId,
                    UIA_TextControlTypeId,
                ];
                let mut type_cond = automation
                    .CreatePropertyCondition(
                        UIA_ControlTypePropertyId,
                        &VARIANT::from(interactive_types[0].0),
                    )
                    .ok();
                for ty in &interactive_types[1..] {
                    if let (Some(prev), Ok(next)) = (
                        type_cond.take(),
                        automation.CreatePropertyCondition(
                            UIA_ControlTypePropertyId,
                            &VARIANT::from(ty.0),
                        ),
                    ) {
                        type_cond = automation.CreateOrCondition(&prev, &next).ok();
                    }
                }

                if let (Some(type_cond), Ok(cache)) = (type_cond, automation.CreateCacheRequest())
                    && let Ok(visible_interactive) =
                        automation.CreateAndCondition(&visible_cond, &type_cond)
                    && let Ok(controls_cond) =
                        automation.CreateAndCondition(&owner_cond, &visible_interactive)
                {
                    let _ = cache.AddProperty(UIA_BoundingRectanglePropertyId);
                    let _ = cache.AddProperty(UIA_ControlTypePropertyId);
                    let _ = cache.AddProperty(UIA_IsOffscreenPropertyId);
                    let _ = cache.SetTreeScope(TreeScope_Element);
                    let _ = cache.SetAutomationElementMode(AutomationElementMode_None);

                    if let Ok(hosts) = root.FindAll(TreeScope_Children, &owner_cond)
                        && let Ok(host_count) = hosts.Length()
                    {
                        for i in 0..host_count {
                            let Ok(host) = hosts.GetElement(i) else {
                                continue;
                            };
                            // Crucial fix: inspect `host` ITSELF (Start & Task View are direct
                            // children of Shell_TrayWnd and have zero descendants!).
                            if let Ok(cached_host) = host.BuildUpdatedCache(&cache)
                                && cached_host
                                    .CachedIsOffscreen()
                                    .ok()
                                    .is_some_and(|off| !off.as_bool())
                                && cached_host
                                    .CachedControlType()
                                    .ok()
                                    .is_some_and(|ct| interactive_types.contains(&ct))
                                && let Ok(rc) = cached_host.CachedBoundingRectangle()
                            {
                                push_rect(&mut out, &rc);
                            }

                            if let Ok(controls) = host.FindAllBuildCache(
                                TreeScope_Descendants,
                                &controls_cond,
                                &cache,
                            ) && let Ok(len) = controls.Length()
                            {
                                for j in 0..len {
                                    let Ok(el) = controls.GetElement(j) else {
                                        continue;
                                    };
                                    if let Ok(rc) = el.CachedBoundingRectangle() {
                                        push_rect(&mut out, &rc);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Guarantee Start button left safety floor on Windows 10 even during Explorer restart.
            push_range(&mut out, origin, origin + 48. * scale);

            out
        }
    }

    pub fn spawn(
        shared: Arc<Mutex<StripSnapshot>>,
        tx: UnboundedSender<StripAction>,
    ) -> StripHandle {
        let occupancy = Arc::new(Mutex::new(OccupancyCache::default()));
        let occupancy_bg = occupancy.clone();
        let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = stop_flag.clone();
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();

        thread::Builder::new()
            .name("sonora-taskbar-strip".to_owned())
            .spawn(move || unsafe {
                let tid = windows::Win32::System::Threading::GetCurrentThreadId();
                let _ = tid_tx.send(tid);
                spawn_occupancy_worker(occupancy_bg, stop_bg, tid);

                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let strip_class = w!("SonoraTaskbarStripClass");
                let card_class = w!("SonoraTaskbarCardClass");
                let wc_strip = WNDCLASSW {
                    lpfnWndProc: Some(strip_wndproc),
                    hInstance: hinst.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    lpszClassName: strip_class,
                    ..Default::default()
                };
                let wc_card = WNDCLASSW {
                    lpfnWndProc: Some(card_wndproc),
                    hInstance: hinst.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    lpszClassName: card_class,
                    ..Default::default()
                };
                RegisterClassW(&wc_strip);
                RegisterClassW(&wc_card);

                let Ok(hwnd) = CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                    strip_class,
                    w!("Sonora Taskbar Strip"),
                    WS_POPUP,
                    0,
                    0,
                    340,
                    40,
                    None,
                    None,
                    Some(hinst.into()),
                    Some(null()),
                ) else {
                    log::warn!("taskbar strip: CreateWindowExW failed");
                    return;
                };

                let Ok(card_hwnd) = CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                    card_class,
                    w!("Sonora Taskbar Card"),
                    WS_POPUP,
                    0,
                    0,
                    360,
                    106,
                    None,
                    None,
                    Some(hinst.into()),
                    Some(null()),
                ) else {
                    let _ = DestroyWindow(hwnd);
                    log::warn!("taskbar strip: card CreateWindowExW failed");
                    return;
                };

                let screen_dc = GetDC(None);
                let state = Box::new(StripState {
                    hwnd,
                    card_hwnd,
                    screen_dc,
                    strip_surface: None,
                    card_surface: None,
                    scratch: None,
                    fonts: None,
                    icons: IconCache::default(),
                    curr_mask: TextMask::default(),
                    prev_mask: TextMask::default(),
                    card_title_mask: TextMask::default(),
                    card_artist_mask: TextMask::default(),
                    card_source_mask: TextMask::default(),
                    card_elapsed_mask: TextMask::default(),
                    card_total_mask: TextMask::default(),
                    strip_cover: RoundedCover::default(),
                    card_cover: RoundedCover::default(),
                    shared,
                    occupancy,
                    tx,
                    last_shell: None,
                    last_rect: None,
                    last_log_sig: None,
                    hovered_btn: None,
                    card_hovered_btn: None,
                    last_snapshot: StripSnapshot::default(),
                    prev_text: None,
                    anim_start: None,
                    anim_running: false,
                    listening: None,
                    vis_bars: [0.; VIS_FULL_BARS],
                    vis_peaks: [0.; VIS_FULL_BARS],
                    vis_phase: 0.,
                    card_open: false,
                    card_rect: None,
                    hover_enter_at: None,
                    hover_leave_at: None,
                });
                let state_ptr = Box::into_raw(state);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                SetWindowLongPtrW(card_hwnd, GWLP_USERDATA, state_ptr as isize);

                let _ = SetTimer(Some(hwnd), TIMER_LAYOUT, 500, None);
                let _ = SetTimer(Some(hwnd), TIMER_CARD, 80, None);
                (*state_ptr).sync();

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    if msg.hwnd.0.is_null() {
                        match msg.message {
                            WM_REFRESH => (*state_ptr).sync(),
                            WM_SHUTDOWN => {
                                let _ = DestroyWindow(card_hwnd);
                                let _ = DestroyWindow(hwnd);
                                break;
                            }
                            _ => {}
                        }
                        continue;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                drop(Box::from_raw(state_ptr));
            })
            .expect("cannot spawn taskbar strip thread");

        let thread_id = tid_rx.recv().unwrap_or(0);
        StripHandle {
            thread_id,
            stop_flag,
        }
    }

    unsafe extern "system" fn strip_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut StripState;
            if ptr.is_null() {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let state = &mut *ptr;
            match msg {
                WM_TIMER if wparam.0 == TIMER_ANIM => {
                    if let Some(rc) = state.last_rect {
                        let scale = state.last_shell.map(|s| state.scale(s)).unwrap_or(1.);
                        state.paint_strip(&rc, scale);
                        if state.card_open && state.last_snapshot.playing {
                            state.paint_card(&rc, scale);
                        }
                    }
                    state.update_anim_timer();
                    LRESULT(0)
                }
                WM_TIMER if wparam.0 == TIMER_CARD => {
                    state.poll_hover_card();
                    LRESULT(0)
                }
                WM_TIMER if wparam.0 == TIMER_LAYOUT => {
                    if state.hovered_btn.is_some() {
                        let mut pt = POINT::default();
                        let mut rc = RECT::default();
                        if GetCursorPos(&mut pt).is_ok()
                            && GetWindowRect(hwnd, &mut rc).is_ok()
                            && (pt.x < rc.left
                                || pt.x >= rc.right
                                || pt.y < rc.top
                                || pt.y >= rc.bottom)
                        {
                            state.hovered_btn = None;
                            let scale = state.last_shell.map(|s| state.scale(s)).unwrap_or(1.);
                            state.paint_strip(&rc, scale);
                        }
                    }
                    state.sync();
                    LRESULT(0)
                }
                WM_MOUSEMOVE => {
                    let x = (lparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    if let Some(rc) = state.last_rect {
                        let scale = state.last_shell.map(|s| state.scale(s)).unwrap_or(1.);
                        let layout = state.strip_layout(
                            rc.right - rc.left,
                            rc.bottom - rc.top,
                            scale,
                            &state.last_snapshot,
                        );
                        let hit = layout
                            .btns
                            .iter()
                            .position(|b| x >= b.left && x < b.right && y >= b.top && y < b.bottom);
                        if hit != state.hovered_btn {
                            state.hovered_btn = hit;
                            state.paint_strip(&rc, scale);
                        }
                    }
                    LRESULT(0)
                }
                WM_LBUTTONDOWN => {
                    let x = (lparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    if let Some(rc) = state.last_rect {
                        let scale = state.last_shell.map(|s| state.scale(s)).unwrap_or(1.);
                        let layout = state.strip_layout(
                            rc.right - rc.left,
                            rc.bottom - rc.top,
                            scale,
                            &state.last_snapshot,
                        );
                        let action = if x >= layout.btns[0].left
                            && x < layout.btns[0].right
                            && y >= layout.btns[0].top
                            && y < layout.btns[0].bottom
                        {
                            StripAction::Previous
                        } else if x >= layout.btns[1].left
                            && x < layout.btns[1].right
                            && y >= layout.btns[1].top
                            && y < layout.btns[1].bottom
                        {
                            StripAction::Toggle
                        } else if x >= layout.btns[2].left
                            && x < layout.btns[2].right
                            && y >= layout.btns[2].top
                            && y < layout.btns[2].bottom
                        {
                            StripAction::Next
                        } else if state.last_snapshot.card_enabled && state.last_snapshot.has_track
                        {
                            if state.card_open {
                                state.hide_card();
                            } else {
                                state.show_card();
                            }
                            return LRESULT(0);
                        } else {
                            StripAction::FocusApp
                        };
                        let _ = state.tx.send(action);
                    }
                    LRESULT(0)
                }
                WM_DESTROY => {
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }

    unsafe extern "system" fn card_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut StripState;
            if ptr.is_null() {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let state = &mut *ptr;
            let hit_rect = |rc: &RECT, x: i32, y: i32| {
                x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
            };
            match msg {
                WM_MOUSEMOVE => {
                    let x = (lparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    let scale = state.last_shell.map(|s| state.scale(s)).unwrap_or(1.);
                    let cl = state.card_layout(scale);
                    let hit = if hit_rect(&cl.prev, x, y) {
                        Some(0)
                    } else if hit_rect(&cl.toggle, x, y) {
                        Some(1)
                    } else if hit_rect(&cl.next, x, y) {
                        Some(2)
                    } else if hit_rect(&cl.like, x, y) {
                        Some(3)
                    } else if hit_rect(&cl.repeat, x, y) {
                        Some(4)
                    } else if hit_rect(&cl.open, x, y) {
                        Some(5)
                    } else {
                        None
                    };
                    if hit != state.card_hovered_btn {
                        state.card_hovered_btn = hit;
                        if let Some(rc) = state.last_rect {
                            state.paint_card(&rc, scale);
                        }
                    }
                    LRESULT(0)
                }
                WM_LBUTTONDOWN => {
                    let x = (lparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    let scale = state.last_shell.map(|s| state.scale(s)).unwrap_or(1.);
                    let cl = state.card_layout(scale);
                    let action = if hit_rect(&cl.prev, x, y) {
                        Some(StripAction::Previous)
                    } else if hit_rect(&cl.toggle, x, y) {
                        Some(StripAction::Toggle)
                    } else if hit_rect(&cl.next, x, y) {
                        Some(StripAction::Next)
                    } else if hit_rect(&cl.like, x, y) {
                        Some(StripAction::ToggleLike)
                    } else if hit_rect(&cl.repeat, x, y) {
                        Some(StripAction::ToggleRepeat)
                    } else if hit_rect(&cl.open, x, y) {
                        Some(StripAction::OpenSettings)
                    } else if hit_rect(&cl.cover_rect, x, y) {
                        Some(StripAction::FocusApp)
                    } else if hit_rect(&cl.seek_bar, x, y) {
                        let w = (cl.seek_bar.right - cl.seek_bar.left).max(1) as f32;
                        let frac = ((x - cl.seek_bar.left) as f32 / w).clamp(0., 1.);
                        Some(StripAction::Seek(frac))
                    } else {
                        None
                    };
                    if let Some(action) = action {
                        let _ = state.tx.send(action);
                    }
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_space_avoids_start_links_centered_icons_and_tray() {
        let occupied = [
            Interval {
                start: 0.,
                end: 96.,
            }, // Start + Task View
            Interval {
                start: 96.,
                end: 162.,
            }, // || Links >>
            Interval {
                start: 500.,
                end: 820.,
            }, // Centered app icons
            Interval {
                start: 1120.,
                end: 1366.,
            }, // Argus + tray + clock
        ];
        // Left prefers the gap after Links (172..490), never overlapping Start/Task View/Links!
        let left = try_place_free_space(1366., 280., -1., &occupied, 10., 110.).unwrap();
        assert!(left.start >= 172. && left.end <= 490.);
        // Right prefers the gap before Argus/tray (830..1110)!
        let right = try_place_free_space(1366., 280., 1367., &occupied, 10., 110.).unwrap();
        assert!(right.start >= 830. && right.end <= 1110.);
    }

    #[test]
    fn sweep_uses_word_timings_when_present() {
        let words = [(0.0, 1.0, 0.4), (1.0, 2.0, 1.0)];
        assert!((evaluate_sweep(0.5, 4.0, &words) - 0.2).abs() < 0.01);
        assert!((evaluate_sweep(1.5, 4.0, &words) - 0.7).abs() < 0.01);
        assert!((evaluate_sweep(2.5, 4.0, &words) - 1.0).abs() < 0.01);
    }
}
