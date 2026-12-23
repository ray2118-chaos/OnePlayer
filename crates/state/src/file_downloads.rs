//! Tracks saved as plain audio files with an on-demand managed yt-dlp, so any media player
//! plays them.
//!
//! Coordinates per-track state, a small concurrency limit (`MAX_CONCURRENT`), clean process-tree
//! cancellation, metadata/cover/lyrics tagging via `lofty`, custom download folders, format and
//! filename layout settings, format-aware duplicate detection, job history for the queue panel,
//! and throttled startup yt-dlp update checks.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use gpui::{App, Context, Entity, EventEmitter, Task};
use i18n::t;
use music::credentials;
use music::features::{
    DownloadFormat, FileDownloadRequest, YtDlpDownloads, YtDlpFailure, YtDlpStatus, YtDlpUpdate,
};
use music::{Fraction, ScanDepth, Track};
use tokio::sync::oneshot;

use crate::{
    AppSettings, Io, Lyrics, Outcome, Playback, Session, SessionEvent, Shelf, Target, Toast,
    Toasts, file_tags,
};

/// Maximum number of yt-dlp downloads allowed to run concurrently.
const MAX_CONCURRENT: usize = 2;
/// How many finished (completed or failed) jobs to keep in the queue panel history.
const MAX_HISTORY: usize = 40;
/// Minimum interval between automatic background yt-dlp update checks at startup.
const AUTO_CHECK_INTERVAL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Maximum wait for fetching lyrics before writing tags without them.
const LYRICS_TIMEOUT: Duration = Duration::from_secs(8);
/// Supported audio extensions checked for format-aware duplicate detection.
const KNOWN_EXTS: &[&str] = &["m4a", "opus", "webm", "mp3", "flac", "ogg"];

/// A downloader plus an optional matching API (set when bridging through YouTube Music).
type DownloadTarget = (
    std::sync::Arc<dyn YtDlpDownloads>,
    Option<std::sync::Arc<dyn music::MusicApi>>,
);

/// Raised when a file download starts, progresses, stops, finishes, or when yt-dlp status changes.
pub struct FileDownloadsChanged;

/// State of checking/installing/updating Sonora's managed yt-dlp binary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum YtDlpUpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate(String),
    Available {
        current: Option<String>,
        latest: String,
    },
    Installing,
    Failed(String),
}

/// Lifecycle state of one job shown in the download queue panel.
#[derive(Clone, Debug, PartialEq)]
pub enum JobState {
    Running { progress: Option<f32> },
    Queued,
    Done { path: PathBuf },
    Failed { error: String },
}

/// Snapshot of one active, queued, completed, or failed download job.
#[derive(Clone, Debug)]
pub struct DownloadJob {
    pub id: String,
    pub track: Track,
    pub state: JobState,
}

/// One active download under way.
struct Running {
    serial: u64,
    track: Track,
    progress: Fraction,
    cancel: Option<oneshot::Sender<()>>,
    _apply: Task<()>,
}

/// One track waiting for a free download slot.
struct Queued {
    id: String,
    track: Track,
}

/// One finished (completed or failed) job retained for the queue panel.
struct FinishedJob {
    id: String,
    track: Track,
    state: JobState,
}

/// Coordinates plain audio file downloads via yt-dlp.
pub struct FileDownloads {
    session: Entity<Session>,
    playback: Entity<Playback>,
    settings: Entity<AppSettings>,
    lyrics: Entity<Lyrics>,
    io: Io,
    running: HashMap<String, Running>,
    queue: VecDeque<Queued>,
    history: VecDeque<FinishedJob>,
    /// Tracks saved during this session keyed by provider id, so the folder button still works
    /// even if format or layout settings change afterwards.
    saved_paths: HashMap<String, PathBuf>,
    serial: u64,
    status: YtDlpStatus,
    update_state: YtDlpUpdateState,
    installing_deno: bool,
    auto_check_done: bool,
    _tool_task: Option<Task<()>>,
    _deno_task: Option<Task<()>>,
    _progress_tick: Option<Task<()>>,
}

impl EventEmitter<FileDownloadsChanged> for FileDownloads {}

impl FileDownloads {
    pub fn new(
        session: Entity<Session>,
        playback: Entity<Playback>,
        settings: Entity<AppSettings>,
        lyrics: Entity<Lyrics>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedOut => this.stop_all(cx),
            SessionEvent::SignedIn => {
                this.refresh_status_inner(true, cx);
            }
            _ => {}
        })
        .detach();
        let mut this = Self {
            session,
            playback,
            settings,
            lyrics,
            io,
            running: HashMap::new(),
            queue: VecDeque::new(),
            history: VecDeque::new(),
            saved_paths: HashMap::new(),
            serial: 0,
            status: YtDlpStatus::default(),
            update_state: YtDlpUpdateState::Idle,
            installing_deno: false,
            auto_check_done: false,
            _tool_task: None,
            _deno_task: None,
            _progress_tick: None,
        };
        this.refresh_status_inner(true, cx);
        this
    }

    pub fn status(&self) -> &YtDlpStatus {
        &self.status
    }

    pub fn update_state(&self) -> &YtDlpUpdateState {
        &self.update_state
    }

    pub fn installing_deno(&self) -> bool {
        self.installing_deno
    }

    pub fn running(&self, id: &str) -> bool {
        self.running.contains_key(id)
    }

    pub fn queued(&self, id: &str) -> bool {
        self.queue.iter().any(|item| item.id == id)
    }

    pub fn busy(&self) -> bool {
        !self.running.is_empty() || !self.queue.is_empty()
    }

    pub fn fraction(&self, id: &str) -> Option<f32> {
        self.running.get(id)?.progress.get()
    }

    /// Returns all active, queued, and recent finished jobs for display in the queue panel.
    pub fn jobs(&self) -> Vec<DownloadJob> {
        let mut list =
            Vec::with_capacity(self.running.len() + self.queue.len() + self.history.len());
        for (id, run) in &self.running {
            list.push(DownloadJob {
                id: id.clone(),
                track: run.track.clone(),
                state: JobState::Running {
                    progress: run.progress.get(),
                },
            });
        }
        for queued in &self.queue {
            list.push(DownloadJob {
                id: queued.id.clone(),
                track: queued.track.clone(),
                state: JobState::Queued,
            });
        }
        for done in &self.history {
            list.push(DownloadJob {
                id: done.id.clone(),
                track: done.track.clone(),
                state: done.state.clone(),
            });
        }
        list
    }

    /// Removes all completed and failed jobs from the queue history.
    pub fn clear_finished(&mut self, cx: &mut Context<Self>) {
        self.history.clear();
        cx.emit(FileDownloadsChanged);
        cx.notify();
    }

    /// Removes one finished job from the queue history.
    pub fn remove_job(&mut self, id: &str, cx: &mut Context<Self>) {
        self.history.retain(|job| job.id != id);
        cx.emit(FileDownloadsChanged);
        cx.notify();
    }

    /// Retries a failed job from the queue history.
    pub fn retry(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(pos) = self.history.iter().position(|job| job.id == id) else {
            return;
        };
        let Some(job) = self.history.remove(pos) else {
            return;
        };
        self.enqueue(job.id, job.track, true, cx);
    }

    /// The effective folder where plain audio files for the active provider are saved.
    /// Uses the user-chosen folder if configured, otherwise `vault.downloads_of(provider)`.
    pub fn effective_folder(&self, cx: &App) -> anyhow::Result<PathBuf> {
        if let Some(custom) = self.settings.read(cx).download_folder() {
            std::fs::create_dir_all(&custom)
                .with_context(|| format!("cannot create download folder {}", custom.display()))?;
            return Ok(custom);
        }
        let slug = self
            .session
            .read(cx)
            .provider_slug()
            .context("no active provider")?;
        let kind = credentials::kind(slug);
        self.playback.read(cx).vault().downloads_of(kind)
    }

    /// Returns the already-downloaded file path for `track` if it exists on disk — checking the
    /// session cache first, then the configured format extension, then all supported audio
    /// extensions so changing format settings never loses track of existing downloads.
    pub fn existing_path(&self, track: &Track, cx: &App) -> Option<PathBuf> {
        if let Some(id) = track.provider_id()
            && let Some(path) = self.saved_paths.get(id)
            && path.is_file()
        {
            return Some(path.clone());
        }
        let folder = self.effective_folder(cx).ok()?;
        let settings = self.settings.read(cx);
        let format = settings.download_format();
        let layout = settings.download_layout();
        let stem = file_tags::stem_for(track, layout);
        if let Some(ext) = format.ext() {
            let preferred = with_ext(&folder.join(&stem), ext);
            if preferred.is_file() {
                return Some(preferred);
            }
        }
        KNOWN_EXTS
            .iter()
            .map(|ext| with_ext(&folder.join(&stem), ext))
            .find(|candidate| candidate.is_file())
    }

    /// Starts downloading `track` (or queues it if `MAX_CONCURRENT` are already running), or
    /// cancels it if it is already downloading or queued.
    pub fn toggle(&mut self, track: &Track, cx: &mut Context<Self>) {
        let Some(id) = track.provider_id().map(str::to_owned) else {
            return;
        };
        if self.running.contains_key(&id) || self.queued(&id) {
            self.stop(&id, cx);
            return;
        }
        self.enqueue(id, track.clone(), true, cx);
    }

    /// Returns `true` when the active provider has native yt-dlp downloads OR a YouTube Music
    /// guest downloader bridge is available (so Spotify tracks can also be saved via yt-dlp).
    pub fn available(&self, cx: &App) -> bool {
        let session = self.session.read(cx);
        session
            .features_of(Shelf::Streaming)
            .has::<dyn YtDlpDownloads>()
            || (session.provider_slug().is_some() && session.guest_downloader("youtube").is_some())
    }

    fn downloader(&self, cx: &App) -> Option<DownloadTarget> {
        let session = self.session.read(cx);
        if let Some(native) = session
            .features_of(Shelf::Streaming)
            .get::<dyn YtDlpDownloads>()
        {
            return Some((native, None));
        }
        if session.provider_slug().is_some()
            && let Some((api, guest)) = session.guest_downloader("youtube")
        {
            return Some((guest, Some(api)));
        }
        None
    }

    /// Queues a batch of tracks (from an album, playlist, or multi-track selection), skipping
    /// local tracks, duplicates already active/queued, and tracks already present on disk.
    pub fn queue_tracks(&mut self, tracks: &[Track], cx: &mut Context<Self>) {
        if !self.available(cx) {
            return;
        }
        let mut added = 0usize;
        for track in tracks {
            let Some(id) = track.provider_id().map(str::to_owned) else {
                continue;
            };
            if self.running.contains_key(&id)
                || self.queued(&id)
                || self.existing_path(track, cx).is_some()
            {
                continue;
            }
            self.enqueue(id, track.clone(), false, cx);
            added += 1;
        }
        if added > 0 {
            Toasts::post(
                Toast::new(Outcome::Plain, "toast-file-downloads-queued")
                    .single_line()
                    .count(added),
                cx,
            );
        }
    }

    fn enqueue(&mut self, id: String, track: Track, announce_single: bool, cx: &mut Context<Self>) {
        self.history.retain(|job| job.id != id);
        if self.running.len() < MAX_CONCURRENT {
            self.start(id, track, announce_single, cx);
        } else {
            if announce_single {
                Toasts::post(
                    Toast::new(Outcome::Plain, "toast-file-download-queued")
                        .single_line()
                        .name(track.name.clone()),
                    cx,
                );
            }
            self.queue.push_back(Queued { id, track });
            cx.emit(FileDownloadsChanged);
            cx.notify();
        }
    }

    fn start(&mut self, id: String, track: Track, announce: bool, cx: &mut Context<Self>) {
        let Some((downloader, bridge_api)) = self.downloader(cx) else {
            return;
        };
        let folder = match self.effective_folder(cx) {
            Ok(folder) => folder,
            Err(error) => {
                let detail = format!("{error:#}");
                log::warn!("downloads: cannot open download folder: {detail}");
                self.push_history(
                    id,
                    track.clone(),
                    JobState::Failed {
                        error: detail.clone(),
                    },
                );
                Toasts::post(
                    Toast::new(Outcome::Failed, "toast-file-download-failed")
                        .single_line()
                        .name(track.name)
                        .detail(detail),
                    cx,
                );
                cx.emit(FileDownloadsChanged);
                cx.notify();
                return;
            }
        };

        let settings = self.settings.read(cx);
        let format = settings.download_format();
        let layout = settings.download_layout();
        let stem = file_tags::stem_for(&track, layout);
        let request = FileDownloadRequest {
            track_id: id.clone(),
            folder,
            stem,
            format,
        };

        // Kick off lyrics lookup alongside the download so synced LRC tags are ready immediately.
        let lyrics_task = track
            .id
            .as_ref()
            .map(|track_id| self.lyrics.read(cx).for_song(track_id, &track, cx));

        let progress = Fraction::default();
        let serial = self.serial;
        self.serial += 1;
        let name = track.name.clone();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let work = self.io.spawn({
            let (downloader, progress, track) =
                (downloader.clone(), progress.clone(), track.clone());
            async move {
                let mut request = request;
                // When saving from a provider without native yt-dlp (e.g. Spotify), match the
                // track on YouTube Music first and pass the matched video id to yt-dlp while
                // keeping the original provider's metadata, cover art, filename and lyrics.
                if let Some(api) = bridge_api {
                    let mut artists: Vec<String> = track
                        .artist_refs
                        .iter()
                        .map(|artist| artist.name.clone())
                        .collect();
                    if artists.is_empty() && !track.artists.is_empty() {
                        artists.push(track.artists.to_string());
                    }
                    let song = music::SongRef {
                        title: track.name.clone(),
                        artists,
                        album: track.album.to_string(),
                        duration: track.duration,
                        isrc: None,
                        explicit: track.explicit,
                    };
                    let here = logic::matching::Here {
                        api: api.as_ref(),
                        isrc: None,
                    };
                    let hit = logic::matching::find(&song, here).await?.with_context(|| {
                        format!("no YouTube Music match found for {}", track.name)
                    })?;
                    let matched_id = hit
                        .track
                        .provider_id()
                        .map(str::to_owned)
                        .context("matched YouTube Music track has no id")?;
                    request.track_id = matched_id;
                }
                let saved = downloader
                    .download_file(request, progress, cancel_rx)
                    .await?;
                let fetched_lyrics = match lyrics_task {
                    Some(task) => tokio::time::timeout(LYRICS_TIMEOUT, task)
                        .await
                        .ok()
                        .and_then(Result::ok),
                    None => None,
                };
                if let Err(error) = file_tags::embed(saved.clone(), track, fetched_lyrics).await {
                    log::warn!("downloads: saved file but failed to write tags: {error:#}");
                }
                Ok::<PathBuf, anyhow::Error>(saved)
            }
        });

        let apply = cx.spawn({
            let id = id.clone();
            let name = name.clone();
            async move |this, cx| {
                let saved = match work.await {
                    Ok(result) => result,
                    Err(join_error) => Err(anyhow::anyhow!("download task failed: {join_error}")),
                };
                this.update(cx, |this, cx| this.finished(&id, serial, name, saved, cx))
                    .ok();
            }
        });

        if announce {
            Toasts::post(
                Toast::new(Outcome::Plain, "toast-file-download-started")
                    .single_line()
                    .name(name)
                    .target(Some(Target::Song(id.clone().into()))),
                cx,
            );
        }

        self.running.insert(
            id,
            Running {
                serial,
                track,
                progress,
                cancel: Some(cancel_tx),
                _apply: apply,
            },
        );
        self.ensure_progress_tick(cx);
        cx.emit(FileDownloadsChanged);
        cx.notify();
    }

    fn ensure_progress_tick(&mut self, cx: &mut Context<Self>) {
        if self._progress_tick.is_some() || self.running.is_empty() {
            return;
        }
        self._progress_tick = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.running.is_empty() {
                            this._progress_tick = None;
                            false
                        } else {
                            cx.emit(FileDownloadsChanged);
                            cx.notify();
                            true
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }

    /// Cancels a running or queued download and cleans up any partial files it wrote.
    pub fn stop(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(pos) = self.queue.iter().position(|item| item.id == id) {
            if let Some(removed) = self.queue.remove(pos) {
                Toasts::post(
                    Toast::new(Outcome::Plain, "toast-file-download-cancelled")
                        .single_line()
                        .name(removed.track.name),
                    cx,
                );
                cx.emit(FileDownloadsChanged);
                cx.notify();
            }
            return;
        }
        let Some(mut running) = self.running.remove(id) else {
            return;
        };
        if let Some(cancel) = running.cancel.take() {
            let _ = cancel.send(());
        }
        Toasts::post(
            Toast::new(Outcome::Plain, "toast-file-download-cancelled")
                .single_line()
                .name(running.track.name),
            cx,
        );
        self.drain_queue(cx);
        cx.emit(FileDownloadsChanged);
        cx.notify();
    }

    /// Stops every active and queued file download (e.g. when signing out).
    pub fn stop_all(&mut self, cx: &mut Context<Self>) {
        self.queue.clear();
        for (_, mut running) in self.running.drain() {
            if let Some(cancel) = running.cancel.take() {
                let _ = cancel.send(());
            }
        }
        cx.emit(FileDownloadsChanged);
        cx.notify();
    }

    fn drain_queue(&mut self, cx: &mut Context<Self>) {
        while self.running.len() < MAX_CONCURRENT {
            let Some(next) = self.queue.pop_front() else {
                break;
            };
            self.start(next.id, next.track, false, cx);
        }
    }

    fn push_history(&mut self, id: String, track: Track, state: JobState) {
        self.history.retain(|job| job.id != id);
        self.history.push_front(FinishedJob { id, track, state });
        while self.history.len() > MAX_HISTORY {
            self.history.pop_back();
        }
    }

    fn finished(
        &mut self,
        id: &str,
        serial: u64,
        name: String,
        saved: anyhow::Result<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.running.get(id) else {
            return;
        };
        if entry.serial != serial {
            return;
        }
        let running = self.running.remove(id).expect("checked present");
        match saved {
            Ok(file) => {
                log::info!("downloads: saved {name} as {}", file.display());
                self.saved_paths.insert(id.to_owned(), file.clone());
                self.push_history(id.to_owned(), running.track, JobState::Done { path: file });
                let has_local = !self.session.read(cx).local_paths().is_empty();
                if has_local {
                    let session = self.session.clone();
                    session.update(cx, |session, cx| {
                        session.rescan_local(ScanDepth::Quick, cx);
                    });
                }
                Toasts::post(
                    Toast::new(Outcome::Done, "toast-file-saved")
                        .single_line()
                        .name(name)
                        .target(Some(Target::Song(id.to_owned().into()))),
                    cx,
                );
            }
            Err(error)
                if matches!(
                    error.downcast_ref::<YtDlpFailure>(),
                    Some(YtDlpFailure::Cancelled)
                ) =>
            {
                log::info!("downloads: cancelled {name}");
            }
            Err(error) => {
                let detail = friendly_error(&error);
                log::warn!("downloads: cannot save {name}: {error:#}");
                self.push_history(
                    id.to_owned(),
                    running.track,
                    JobState::Failed {
                        error: detail.clone(),
                    },
                );
                Toasts::post(
                    Toast::new(Outcome::Failed, "toast-file-download-failed")
                        .single_line()
                        .name(name)
                        .detail(detail),
                    cx,
                );
            }
        }
        self.drain_queue(cx);
        cx.emit(FileDownloadsChanged);
        cx.notify();
    }

    /// Probes the installed yt-dlp, ffmpeg, and JS runtime status off the main thread.
    pub fn refresh_status(&mut self, cx: &mut Context<Self>) {
        self.refresh_status_inner(false, cx);
    }

    fn refresh_status_inner(&mut self, maybe_auto_check: bool, cx: &mut Context<Self>) {
        let Some((downloader, _)) = self.downloader(cx) else {
            return;
        };
        let work = self.io.spawn(async move { downloader.status().await });
        self._tool_task = Some(cx.spawn(async move |this, cx| {
            let Ok(status) = work.await else {
                return;
            };
            this.update(cx, |this, cx| {
                this.status = status.clone();
                cx.emit(FileDownloadsChanged);
                cx.notify();
                if maybe_auto_check
                    && !this.auto_check_done
                    && status.managed
                    && status.version.is_some()
                    && should_auto_check()
                {
                    this.auto_check_done = true;
                    this.auto_check_silent(cx);
                }
            })
            .ok();
        }));
    }

    /// Quietly checks GitHub Releases at most once a week and notifies only when an update exists.
    fn auto_check_silent(&mut self, cx: &mut Context<Self>) {
        let Some((downloader, _)) = self.downloader(cx) else {
            return;
        };
        record_auto_check();
        let work = self
            .io
            .spawn(async move { downloader.check_update().await });
        self._tool_task = Some(cx.spawn(async move |this, cx| {
            let Ok(Ok(YtDlpUpdate::Available { current, latest })) = work.await else {
                return;
            };
            this.update(cx, |this, cx| {
                this.update_state = YtDlpUpdateState::Available {
                    current,
                    latest: latest.clone(),
                };
                Toasts::post(
                    Toast::new(Outcome::Plain, "toast-ytdlp-update-available")
                        .single_line()
                        .name(latest),
                    cx,
                );
                cx.emit(FileDownloadsChanged);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Checks GitHub Releases for a newer yt-dlp build.
    pub fn check_update(&mut self, cx: &mut Context<Self>) {
        let Some((downloader, _)) = self.downloader(cx) else {
            return;
        };
        record_auto_check();
        self.update_state = YtDlpUpdateState::Checking;
        cx.emit(FileDownloadsChanged);
        cx.notify();

        let work = self
            .io
            .spawn(async move { downloader.check_update().await });
        self._tool_task = Some(cx.spawn(async move |this, cx| {
            let result = match work.await {
                Ok(result) => result,
                Err(error) => Err(anyhow::anyhow!("{error}")),
            };
            this.update(cx, |this, cx| {
                match result {
                    Ok(YtDlpUpdate::UpToDate { version }) => {
                        this.update_state = YtDlpUpdateState::UpToDate(version.clone());
                        Toasts::post(
                            Toast::new(Outcome::Done, "toast-ytdlp-up-to-date")
                                .single_line()
                                .name(version),
                            cx,
                        );
                    }
                    Ok(YtDlpUpdate::Available { current, latest }) => {
                        this.update_state = YtDlpUpdateState::Available {
                            current,
                            latest: latest.clone(),
                        };
                        Toasts::post(
                            Toast::new(Outcome::Plain, "toast-ytdlp-update-available")
                                .single_line()
                                .name(latest),
                            cx,
                        );
                    }
                    Err(error) => {
                        let detail = format!("{error:#}");
                        this.update_state = YtDlpUpdateState::Failed(detail.clone());
                        Toasts::post(
                            Toast::new(Outcome::Failed, "toast-ytdlp-update-failed")
                                .single_line()
                                .detail(detail),
                            cx,
                        );
                    }
                }
                cx.emit(FileDownloadsChanged);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Downloads or updates Sonora's managed yt-dlp binary and refreshes tool status.
    pub fn install_or_update(&mut self, cx: &mut Context<Self>) {
        let Some((downloader, _)) = self.downloader(cx) else {
            return;
        };
        self.update_state = YtDlpUpdateState::Installing;
        cx.emit(FileDownloadsChanged);
        cx.notify();

        let work = self.io.spawn(async move {
            let version = downloader.install_or_update().await?;
            let status = downloader.status().await;
            Ok::<(String, YtDlpStatus), anyhow::Error>((version, status))
        });
        self._tool_task = Some(cx.spawn(async move |this, cx| {
            let result = match work.await {
                Ok(result) => result,
                Err(error) => Err(anyhow::anyhow!("{error}")),
            };
            this.update(cx, |this, cx| {
                match result {
                    Ok((version, status)) => {
                        this.status = status;
                        this.update_state = YtDlpUpdateState::UpToDate(version.clone());
                        Toasts::post(
                            Toast::new(Outcome::Done, "toast-ytdlp-updated")
                                .single_line()
                                .name(version),
                            cx,
                        );
                    }
                    Err(error) => {
                        let detail = format!("{error:#}");
                        this.update_state = YtDlpUpdateState::Failed(detail.clone());
                        Toasts::post(
                            Toast::new(Outcome::Failed, "toast-ytdlp-update-failed")
                                .single_line()
                                .detail(detail),
                            cx,
                        );
                    }
                }
                cx.emit(FileDownloadsChanged);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Downloads and installs Deno on demand into Sonora's yt-dlp tool folder.
    pub fn install_deno(&mut self, cx: &mut Context<Self>) {
        let Some((downloader, _)) = self.downloader(cx) else {
            return;
        };
        if self.installing_deno {
            return;
        }
        self.installing_deno = true;
        cx.emit(FileDownloadsChanged);
        cx.notify();

        let work = self.io.spawn(async move {
            let version = downloader.install_deno().await?;
            let status = downloader.status().await;
            Ok::<(String, YtDlpStatus), anyhow::Error>((version, status))
        });
        self._deno_task = Some(cx.spawn(async move |this, cx| {
            let result = match work.await {
                Ok(result) => result,
                Err(error) => Err(anyhow::anyhow!("{error}")),
            };
            this.update(cx, |this, cx| {
                this.installing_deno = false;
                match result {
                    Ok((version, status)) => {
                        this.status = status;
                        Toasts::post(
                            Toast::new(Outcome::Done, "toast-deno-installed")
                                .single_line()
                                .name(version),
                            cx,
                        );
                    }
                    Err(error) => {
                        Toasts::post(
                            Toast::new(Outcome::Failed, "toast-deno-install-failed")
                                .single_line()
                                .detail(format!("{error:#}")),
                            cx,
                        );
                    }
                }
                cx.emit(FileDownloadsChanged);
                cx.notify();
            })
            .ok();
        }));
    }

    pub fn missing_ffmpeg_for(&self, format: DownloadFormat) -> bool {
        format.needs_ffmpeg() && !self.status.ffmpeg
    }
}

fn auto_check_file() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("sonora")
        .join("yt-dlp")
        .join("last-check.txt")
}

fn should_auto_check() -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let Ok(text) = std::fs::read_to_string(auto_check_file()) else {
        return true;
    };
    let Ok(last) = text.trim().parse::<u64>() else {
        return true;
    };
    now.saturating_sub(last) >= AUTO_CHECK_INTERVAL.as_secs()
}

fn record_auto_check() {
    let path = auto_check_file();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let _ = std::fs::write(path, format!("{now}\n"));
}

fn with_ext(stem: &std::path::Path, ext: &str) -> PathBuf {
    let mut name = stem.as_os_str().to_os_string();
    name.push(".");
    name.push(ext);
    PathBuf::from(name)
}

fn friendly_error(error: &anyhow::Error) -> String {
    match error.downcast_ref::<YtDlpFailure>() {
        Some(YtDlpFailure::NotInstalled) => t!("ytdlp-error-not-installed").to_string(),
        Some(YtDlpFailure::OutdatedExtractor(_)) => t!("ytdlp-error-outdated").to_string(),
        Some(YtDlpFailure::MissingFfmpeg) => t!("ytdlp-error-missing-ffmpeg").to_string(),
        Some(YtDlpFailure::MissingJsRuntime(_)) => t!("ytdlp-error-missing-js").to_string(),
        Some(YtDlpFailure::Unavailable(_)) => t!("ytdlp-error-unavailable").to_string(),
        Some(YtDlpFailure::RateLimited(_)) => t!("ytdlp-error-rate-limited").to_string(),
        Some(YtDlpFailure::Network(_)) => t!("ytdlp-error-network").to_string(),
        Some(YtDlpFailure::Cancelled) => String::new(),
        Some(YtDlpFailure::Other(detail)) => detail.clone(),
        None => format!("{error:#}"),
    }
}
