use gpui::prelude::*;
use gpui::{AnyElement, App, Context, PathPromptOptions, SharedString, div};
use i18n::t;
use music::features::{DownloadFormat, DownloadLayout, Keeps, PlainDownloads, YtDlpDownloads};
use state::{DownloadJob, JobState, Network, Outcome, Shelf, Sonora, Toasts, YtDlpUpdateState};
use ui::{ActiveTheme as _, Button, Label, MenuItem, Picker, Switch, Text};

use super::Row;
use super::{Group, SettingsView, Slot};
use crate::shared::confirm::{Confirm, Kind};
use crate::shared::row_button::RowButton as _;

/// The bytes in a gigabyte, the unit the cache limit is set in.
const GIGABYTE: u64 = 1 << 30;
const MEGABYTE: u64 = 1 << 20;
const DOWNLOAD_FORMAT_PICKER: &str = "settings-download-format-picker";
const DOWNLOAD_LAYOUT_PICKER: &str = "settings-download-layout-picker";

impl SettingsView {
    /// The storage section: the cache of played tracks, offline mode, downloads, and (when the
    /// active provider supports yt-dlp file downloads) format, folder, layout and yt-dlp tool
    /// controls.
    pub(super) fn storage_groups(&self, cx: &App) -> Vec<Group> {
        let session = self.session.read(cx);
        let features = session.features_of(Shelf::Streaming);
        let has_ytdlp = features.has::<dyn YtDlpDownloads>();
        let mut cache = Vec::new();
        if features.has::<Keeps>() {
            cache.push(Slot::KeepTracks);
            if self.playback.read(cx).keep_tracks() && !self.soloist_plays(cx) {
                cache.push(Slot::CacheSize);
            }
        }
        cache.push(Slot::CacheUsage);

        let mut downloads = vec![Slot::OfflineMode];
        if has_ytdlp {
            downloads.extend([
                Slot::DownloadFolder,
                Slot::DownloadFormat,
                Slot::DownloadLayout,
            ]);
        }
        if session.downloads() && (features.has::<PlainDownloads>() || has_ytdlp) {
            downloads.push(Slot::OpenDownloads);
        }
        downloads.push(Slot::DownloadsUsage);

        let mut groups = vec![
            Group::new("settings-group-cache").rows(cache),
            Group::new("settings-group-downloads").rows(downloads),
        ];
        if has_ytdlp {
            if !self.file_downloads.read(cx).jobs().is_empty() {
                groups
                    .push(Group::new("settings-group-download-queue").rows([Slot::DownloadQueue]));
            }
            groups.push(
                Group::new("settings-group-ytdlp").rows([Slot::YtDlpTool, Slot::YtDlpCompanions]),
            );
        }
        groups
    }

    /// What the cached tracks take on disk, with a button that removes them all. Downloads stay.
    pub(super) fn cache_usage_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let used = self.playback.read(cx).usage().map(|(cache, _)| cache);
        let control = div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                Label::new(size(used))
                    .spoken("cache-used")
                    .text_color(theme.muted_foreground),
            )
            .child(
                Button::new("clear-cache")
                    .label(t!("settings-cache-clear"))
                    .small()
                    .outline()
                    .disabled(used.is_none_or(|used| used == 0))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.playback
                            .update(cx, |playback, cx| playback.clear_cache(cx));
                    })),
            );
        Row::new(t!("settings-space-used"), control).into_any_element()
    }

    /// Offline mode, which keeps Sonora to what was downloaded until it is turned off again.
    pub(super) fn offline_mode_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = Network::offline(cx);
        Row::switch(
            t!("settings-offline-mode"),
            Switch::new("offline-mode", on).on_click(move |_, _, cx| {
                let network = Network::global(cx);
                network.update(cx, |network, cx| network.set_offline(!on, cx));
            }),
        )
        .into_any_element()
    }

    /// Chooses or resets the custom folder where yt-dlp saves plain audio files.
    pub(super) fn download_folder_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let custom = self.settings.read(cx).download_folder();
        let shown = match &custom {
            Some(path) => SharedString::from(path.display().to_string()),
            None => t!("settings-download-folder-default"),
        };
        let has_custom = custom.is_some();
        let control = div()
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(
                div()
                    .max_w(gpui::px(220.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(theme.text(Text::Label))
                    .text_color(theme.muted_foreground)
                    .child(shown),
            )
            .child(
                Button::new("choose-download-folder")
                    .label(t!("settings-download-folder-choose"))
                    .small()
                    .outline()
                    .on_click(cx.listener(|_, _, _, cx| {
                        let receiver = cx.prompt_for_paths(PathPromptOptions {
                            files: false,
                            directories: true,
                            multiple: false,
                            prompt: None,
                        });
                        cx.spawn(async move |this, cx| {
                            let Ok(Ok(Some(paths))) = receiver.await else {
                                return;
                            };
                            let Some(folder) = paths.into_iter().next() else {
                                return;
                            };
                            this.update(cx, |this, cx| {
                                this.settings.update(cx, |settings, cx| {
                                    settings.set_download_folder(Some(folder), cx)
                                });
                                cx.notify();
                            })
                            .ok();
                        })
                        .detach();
                    })),
            )
            .when(has_custom, |row| {
                row.child(
                    Button::new("reset-download-folder")
                        .label(t!("settings-download-folder-reset"))
                        .small()
                        .ghost()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.settings
                                .update(cx, |settings, cx| settings.set_download_folder(None, cx));
                            cx.notify();
                        })),
                )
            });
        Row::new(t!("settings-download-folder"), control).into_any_element()
    }

    /// Chooses the audio format for plain downloads saved with yt-dlp.
    pub(super) fn download_format_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let chosen = self.settings.read(cx).download_format();
        let has_ffmpeg = self.file_downloads.read(cx).status().ffmpeg;

        let picker = Picker::new(
            DOWNLOAD_FORMAT_PICKER,
            &self.popovers,
            i18n::lookup(chosen.key(), None),
        )
        .width(Picker::NARROW)
        .items(DownloadFormat::ALL.iter().copied().map(|format| {
            let mut label = i18n::lookup(format.key(), None).to_string();
            if format.needs_ffmpeg() && !has_ffmpeg {
                label = format!("{label} ({})", t!("settings-ytdlp-needs-ffmpeg"));
            }
            MenuItem::new(format.id(), label)
                .selected(format == chosen)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings
                        .update(cx, |settings, cx| settings.set_download_format(format, cx));
                    this.popovers.close();
                    cx.notify();
                }))
        }));

        let row = Row::picker(t!("settings-download-format"), picker);
        match chosen.needs_ffmpeg() && !has_ffmpeg {
            true => row.warning(t!("settings-download-format-ffmpeg-warning")),
            false => row,
        }
        .into_any_element()
    }

    /// Chooses how plain audio files are named and grouped in folders.
    pub(super) fn download_layout_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let chosen = self.settings.read(cx).download_layout();

        let picker = Picker::new(
            DOWNLOAD_LAYOUT_PICKER,
            &self.popovers,
            i18n::lookup(chosen.key(), None),
        )
        .width(Picker::NARROW)
        .items(DownloadLayout::ALL.iter().copied().map(|layout| {
            MenuItem::new(layout.id(), i18n::lookup(layout.key(), None))
                .selected(layout == chosen)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings
                        .update(cx, |settings, cx| settings.set_download_layout(layout, cx));
                    this.popovers.close();
                    cx.notify();
                }))
        }));

        Row::picker(t!("settings-download-layout"), picker).into_any_element()
    }

    /// Manages the on-demand yt-dlp binary: displays installed version and offers download,
    /// update check, and install/update actions.
    pub(super) fn ytdlp_tool_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let files = self.file_downloads.read(cx);
        let status = files.status().clone();
        let update_state = files.update_state().clone();
        let busy = matches!(
            update_state,
            YtDlpUpdateState::Checking | YtDlpUpdateState::Installing
        );

        let note = match &update_state {
            YtDlpUpdateState::Checking => t!("settings-ytdlp-checking"),
            YtDlpUpdateState::Installing => t!("settings-ytdlp-installing"),
            YtDlpUpdateState::Available { latest, .. } => {
                t!("settings-ytdlp-update-ready", version = latest.as_str())
            }
            YtDlpUpdateState::UpToDate(version) => {
                t!("settings-ytdlp-version", version = version.as_str())
            }
            _ => match &status.version {
                Some(version) => t!("settings-ytdlp-version", version = version.as_str()),
                None => t!("settings-ytdlp-not-installed"),
            },
        };

        let show_install = status.managed
            && (status.version.is_none()
                || matches!(update_state, YtDlpUpdateState::Available { .. }));

        let control = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                Label::new(note)
                    .spoken("settings-ytdlp-status")
                    .text_color(theme.muted_foreground),
            )
            .when(
                status.version.is_some() && status.managed && !show_install,
                |row| {
                    row.child(
                        Button::new("ytdlp-check-update")
                            .label(t!("settings-ytdlp-check"))
                            .small()
                            .outline()
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.file_downloads
                                    .update(cx, |files, cx| files.check_update(cx));
                            })),
                    )
                },
            )
            .when(show_install, |row| {
                let label = match status.version.is_some() {
                    true => t!("settings-ytdlp-update"),
                    false => t!("settings-ytdlp-install"),
                };
                row.child(
                    Button::new("ytdlp-install-update")
                        .label(label)
                        .small()
                        .outline()
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.file_downloads
                                .update(cx, |files, cx| files.install_or_update(cx));
                        })),
                )
            });

        Row::new(t!("settings-ytdlp-title"), control).into_any_element()
    }

    /// Shows active, queued, completed and failed file downloads with Cancel / Retry / Show in
    /// folder / Clear finished controls.
    pub(super) fn download_queue_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let jobs = self.file_downloads.read(cx).jobs();
        let has_finished = jobs
            .iter()
            .any(|job| matches!(job.state, JobState::Done { .. } | JobState::Failed { .. }));

        let mut list = div().flex().flex_col().gap_2().w_full();
        for job in jobs {
            list = list.child(self.queue_job_item(job, cx));
        }

        if has_finished {
            list = list.child(
                div().flex().justify_end().pt_1().child(
                    Button::new("download-queue-clear")
                        .label(t!("settings-download-queue-clear"))
                        .small()
                        .ghost()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.file_downloads
                                .update(cx, |files, cx| files.clear_finished(cx));
                        })),
                ),
            );
        }

        list.into_any_element()
    }

    fn queue_job_item(&self, job: DownloadJob, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let id = job.id.clone();
        let subtitle = match &job.state {
            JobState::Running { progress: Some(p) } => {
                SharedString::from(format!("{}%", (p * 100.).round() as u32))
            }
            JobState::Running { progress: None } => t!("settings-download-queue-running"),
            JobState::Queued => t!("settings-download-queue-queued"),
            JobState::Done { .. } => t!("settings-download-queue-done"),
            JobState::Failed { error } => SharedString::from(error.clone()),
        };

        let is_failed = matches!(job.state, JobState::Failed { .. });
        let action = match job.state {
            JobState::Running { .. } | JobState::Queued => {
                let stop_id = id.clone();
                Button::new(SharedString::from(format!("dl-cancel-{id}")))
                    .label(t!("common-cancel"))
                    .small()
                    .ghost()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.file_downloads
                            .update(cx, |files, cx| files.stop(&stop_id, cx));
                    }))
                    .into_any_element()
            }
            JobState::Done { path } => Button::new(SharedString::from(format!("dl-open-{id}")))
                .label(t!("download-open"))
                .small()
                .outline()
                .on_click(move |_, _, _| reveal_path(&path))
                .into_any_element(),
            JobState::Failed { .. } => {
                let retry_id = id.clone();
                Button::new(SharedString::from(format!("dl-retry-{id}")))
                    .label(t!("settings-download-queue-retry"))
                    .small()
                    .outline()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.file_downloads
                            .update(cx, |files, cx| files.retry(&retry_id, cx));
                    }))
                    .into_any_element()
            }
        };

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .py_1()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(theme.text(Text::Body))
                            .text_color(theme.foreground)
                            .child(job.track.name),
                    )
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(theme.text(Text::Label))
                            .text_color(match is_failed {
                                true => theme.danger,
                                false => theme.muted_foreground,
                            })
                            .child(subtitle),
                    ),
            )
            .child(action)
            .into_any_element()
    }

    /// Shows whether companion tools (`ffmpeg` and a JS runtime like `deno`/`node`) were found,
    /// with an on-demand Install Deno action when no JS runtime is installed.
    pub(super) fn ytdlp_companions_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let files = self.file_downloads.read(cx);
        let status = files.status().clone();
        let installing_deno = files.installing_deno();
        let ffmpeg_label = match status.ffmpeg {
            true => t!("settings-ytdlp-ffmpeg-found"),
            false => t!("settings-ytdlp-ffmpeg-missing"),
        };
        let js_label = match &status.js_runtime {
            Some(name) => t!("settings-ytdlp-js-found", name = name.as_str()),
            None => t!("settings-ytdlp-js-missing"),
        };
        let summary = SharedString::from(format!("{ffmpeg_label} · {js_label}"));
        let control = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                Label::new(summary)
                    .spoken("settings-ytdlp-companions-status")
                    .text_color(theme.muted_foreground),
            )
            .when(status.js_runtime.is_none(), |row| {
                let label = match installing_deno {
                    true => t!("settings-ytdlp-installing"),
                    false => t!("settings-ytdlp-install-deno"),
                };
                row.child(
                    Button::new("ytdlp-install-deno")
                        .label(label)
                        .small()
                        .outline()
                        .disabled(installing_deno)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.file_downloads
                                .update(cx, |files, cx| files.install_deno(cx));
                        })),
                )
            })
            .child(
                Button::new("ytdlp-refresh-status")
                    .label(t!("settings-ytdlp-recheck"))
                    .small()
                    .ghost()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.file_downloads
                            .update(cx, |files, cx| files.refresh_status(cx));
                    })),
            );
        Row::new(t!("settings-ytdlp-companions"), control).into_any_element()
    }

    /// Opens the effective folder where plain audio downloads are saved.
    pub(super) fn open_downloads_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let file_downloads = self.file_downloads.clone();
        let enabled = self.session.read(cx).provider_slug().is_some();

        Button::new("open-downloads")
            .label(t!("settings-downloads-open"))
            .outward(cx)
            .disabled(!enabled)
            .on_click(move |_, _, cx| {
                let opened = file_downloads
                    .read(cx)
                    .effective_folder(cx)
                    .and_then(|folder| open::that_detached(folder).map_err(Into::into));
                if let Err(error) = opened {
                    log::warn!("settings: cannot open downloads folder: {error:#}");
                    Toasts::show(Outcome::Failed, "toast-file-dialog-failed", cx);
                }
            })
            .into_any_element()
    }

    /// What the sealed/vault downloads take on disk, with a button that removes them all once
    /// confirmed. User-chosen custom folders are never touched.
    pub(super) fn downloads_usage_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let used = self
            .playback
            .read(cx)
            .usage()
            .map(|(_, downloads)| downloads);
        let control = div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                Label::new(size(used))
                    .spoken("downloads-used")
                    .text_color(theme.muted_foreground),
            )
            .child(
                Button::new("remove-downloads")
                    .label(t!("settings-downloads-remove"))
                    .small()
                    .outline()
                    .disabled(used.is_none_or(|used| used == 0))
                    .on_click(|_, _, cx| {
                        Confirm::ask(
                            Kind::Downloads,
                            |cx| {
                                let downloads = Sonora::global(cx).downloads.clone();
                                downloads.update(cx, |downloads, cx| downloads.remove_all(cx));
                            },
                            cx,
                        );
                    }),
            );
        Row::new(t!("settings-space-used"), control).into_any_element()
    }
}

/// A size in bytes as a short label: gigabytes to one decimal from a gigabyte up, whole
/// megabytes below. Nothing measured yet reads as measuring.
fn reveal_path(path: &std::path::Path) {
    #[cfg(windows)]
    {
        let mut command = std::process::Command::new("explorer.exe");
        command.arg("/select,").arg(path);
        if command.spawn().is_err()
            && let Some(parent) = path.parent()
        {
            let _ = open::that_detached(parent);
        }
    }
    #[cfg(not(windows))]
    {
        let target = path.parent().unwrap_or(path);
        let _ = open::that_detached(target);
    }
}

fn size(bytes: Option<u64>) -> SharedString {
    let Some(bytes) = bytes else {
        return t!("settings-size-measuring");
    };
    let mut args = i18n::FluentArgs::new();
    match bytes >= GIGABYTE {
        true => {
            args.set("value", format!("{:.1}", bytes as f64 / GIGABYTE as f64));
            i18n::lookup("unit-gb", Some(&args))
        }
        false => {
            args.set("value", (bytes / MEGABYTE) as i64);
            i18n::lookup("unit-mb", Some(&args))
        }
    }
}
