//! What each panel item is and does. Every [`Item`] has one [`Tool`], so a new item is a new
//! implementation here and one line in [`tool`], and the bars, the customize page and the drag
//! that arranges them ask the tool rather than knowing the item.

use gpui::{App, Window};
use input::{
    OpenMiniPlayer, OpenSearch, ShowMembers, ToggleComments, ToggleFullscreen, ToggleLyrics,
    TogglePowerbar, ToggleQueue,
};
use router::{Destination, LibraryTab, NavEntry, SettingsPage, navigate, open_settings};
use state::{Item, SideTab, Slot, Sonora};

use crate::chrome::SidebarRight;
use crate::shared::nav::{any_stations, entry_offered};

/// How an item draws in a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Look {
    /// The button every slot draws its items as, in the slot's own variant.
    Button,
    /// A field showing the Fluent key `hint` until something is typed in it. The bar that holds
    /// it draws the working field and arranging draws it still, at the same size.
    Field { hint: &'static str },
}

/// One kind of item a bar can hold. A page item only names its page and the rest follows from
/// it, while an item that does something else says what a press does and when it is lit.
pub(crate) trait Tool {
    /// The Fluent key naming the item.
    fn label(&self) -> &'static str;

    /// Dynamic Fluent key for tooltip/label based on current app state.
    fn label_for(&self, _cx: &App) -> &'static str {
        self.label()
    }

    /// Optional progress indicator for the button: `Some(Some(0..=1))` for determinate progress,
    /// `Some(None)` for indeterminate spinner, or `None` for the normal icon.
    fn progress(&self, _cx: &App) -> Option<Option<f32>> {
        None
    }

    /// The icon standing for the item.
    fn icon(&self) -> &'static str;

    /// Dynamic icon based on current app state.
    fn icon_for(&self, _cx: &App) -> &'static str {
        self.icon()
    }

    /// The page the item opens, if it opens one.
    fn route(&self) -> Option<Destination> {
        None
    }

    /// Whether the item has anything to show now. One without it stays in its slot but draws
    /// nothing outside the customize page.
    fn present(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    /// Whether what the item opens is on show, or `None` for an item that opens nothing to
    /// light it by.
    fn on(&self, cx: &App) -> Option<bool> {
        let destination = self.route()?;
        Some(destination.same_section(&router::trail(cx).read(cx).current()))
    }

    /// Whether a lit item takes the selected look along a bar, rather than only full ink.
    fn selects(&self) -> bool {
        true
    }

    /// Whether a press does anything now.
    fn enabled(&self, _cx: &App) -> bool {
        true
    }

    /// Whether the item stays beside the leave button while the fullscreen player covers the
    /// bar's end slot. The right panel's tabs and the Sessions picker have places of their own
    /// there.
    fn follows_fullscreen(&self) -> bool {
        true
    }

    /// Whether the bars draw the working item through [`Tool::press`]. A separator is a rule,
    /// and an item with state of its own is drawn by its bar.
    fn pressable(&self) -> bool {
        true
    }

    /// How the item draws in `slot`. An item that looks other than the slot's own buttons there
    /// says so here, and the bars, their tiles and the drag that arranges them all follow it.
    fn look(&self, _slot: Slot) -> Look {
        Look::Button
    }

    /// What a press does. A page item opens its page.
    fn press(&self, _window: &mut Window, cx: &mut App) {
        if let Some(destination) = self.route() {
            navigate(destination, cx);
        }
    }
}

/// The tool of `item`.
pub(crate) fn tool(item: Item) -> &'static dyn Tool {
    match item {
        Item::Home => &Home,
        Item::Search => &Search,
        Item::Picks => &Picks,
        Item::Releases => &Releases,
        Item::History => &History,
        Item::Settings => &Settings,
        Item::Songs => &Library(LibraryTab::Songs),
        Item::Albums => &Library(LibraryTab::Albums),
        Item::Artists => &Library(LibraryTab::Artists),
        Item::Playlists => &Library(LibraryTab::Playlists),
        Item::Radio => &Radio,
        Item::Equalizer => &Equalizer,
        Item::Back => &Back,
        Item::Forward => &Forward,
        Item::Refresh => &Refresh,
        Item::Fullscreen => &Fullscreen,
        Item::MiniPlayer => &MiniPlayer,
        Item::Lyrics => &Side(SideTab::Lyrics),
        Item::Queue => &Side(SideTab::Queue),
        Item::Download => &Download,
        Item::Members => &Side(SideTab::Members),
        Item::Comments => &Side(SideTab::Comments),
        Item::Sessions => &Sessions,
        Item::QuickSearch => &QuickSearch,
        Item::Separator => &Separator,
    }
}

struct Home;

impl Tool for Home {
    fn label(&self) -> &'static str {
        NavEntry::Home.key()
    }

    fn icon(&self) -> &'static str {
        "icons/house.svg"
    }

    fn route(&self) -> Option<Destination> {
        Some(Destination::Home)
    }
}

/// The search page, which opens with its field focused. In the middle of the title bar it is the
/// search field itself.
struct Search;

impl Tool for Search {
    fn label(&self) -> &'static str {
        NavEntry::Search.key()
    }

    fn icon(&self) -> &'static str {
        "icons/search.svg"
    }

    fn route(&self) -> Option<Destination> {
        Some(Destination::Search)
    }

    fn press(&self, window: &mut Window, cx: &mut App) {
        window.dispatch_action(Box::new(OpenSearch), cx);
    }

    fn look(&self, slot: Slot) -> Look {
        match slot {
            Slot::TitleCenter => Look::Field {
                hint: "search-placeholder",
            },
            _ => Look::Button,
        }
    }
}

/// The editors' picks, shown only with a provider whose editors keep such a page.
struct Picks;

impl Tool for Picks {
    fn label(&self) -> &'static str {
        NavEntry::New.key()
    }

    fn icon(&self) -> &'static str {
        "icons/sparkles.svg"
    }

    fn route(&self) -> Option<Destination> {
        Some(Destination::Picks)
    }

    fn present(&self, _window: &Window, cx: &App) -> bool {
        entry_offered(NavEntry::New, cx)
    }
}

/// New releases, shown only with a provider that lists them.
struct Releases;

impl Tool for Releases {
    fn label(&self) -> &'static str {
        NavEntry::Releases.key()
    }

    fn icon(&self) -> &'static str {
        "icons/bell.svg"
    }

    fn route(&self) -> Option<Destination> {
        Some(Destination::Releases)
    }

    fn present(&self, _window: &Window, cx: &App) -> bool {
        entry_offered(NavEntry::Releases, cx)
    }
}

struct History;

impl Tool for History {
    fn label(&self) -> &'static str {
        NavEntry::History.key()
    }

    fn icon(&self) -> &'static str {
        "icons/rotate-ccw-clock.svg"
    }

    fn route(&self) -> Option<Destination> {
        Some(Destination::History)
    }
}

/// Settings, which opens on the page last visited rather than on the one it is lit by.
struct Settings;

impl Tool for Settings {
    fn label(&self) -> &'static str {
        NavEntry::Settings.key()
    }

    fn icon(&self) -> &'static str {
        "icons/settings.svg"
    }

    fn route(&self) -> Option<Destination> {
        Some(Destination::Settings(SettingsPage::Providers))
    }

    fn press(&self, _window: &mut Window, cx: &mut App) {
        open_settings(cx);
    }
}

/// One tab of the library.
struct Library(LibraryTab);

impl Tool for Library {
    fn label(&self) -> &'static str {
        match self.0 {
            LibraryTab::Songs => NavEntry::Songs.key(),
            LibraryTab::Albums => NavEntry::Albums.key(),
            LibraryTab::Artists => NavEntry::Artists.key(),
            LibraryTab::Playlists => NavEntry::Playlists.key(),
        }
    }

    fn icon(&self) -> &'static str {
        self.0.icon()
    }

    fn route(&self) -> Option<Destination> {
        Some(Destination::Library(self.0))
    }
}

/// Radio, shown only once there is a station to play.
struct Radio;

impl Tool for Radio {
    fn label(&self) -> &'static str {
        NavEntry::Radio.key()
    }

    fn icon(&self) -> &'static str {
        "icons/radio.svg"
    }

    fn route(&self) -> Option<Destination> {
        Some(Destination::Radio)
    }

    fn present(&self, _window: &Window, cx: &App) -> bool {
        any_stations(cx)
    }
}

struct Equalizer;

impl Tool for Equalizer {
    fn label(&self) -> &'static str {
        "settings-equalizer"
    }

    fn icon(&self) -> &'static str {
        "icons/sliders-horizontal.svg"
    }

    fn route(&self) -> Option<Destination> {
        Some(Destination::Equalizer)
    }

    /// Lit on the equalizer alone, since it counts as part of Settings for every other item.
    fn on(&self, cx: &App) -> Option<bool> {
        Some(router::trail(cx).read(cx).current() == Destination::Equalizer)
    }
}

struct Back;

impl Tool for Back {
    fn label(&self) -> &'static str {
        "nav-back"
    }

    fn icon(&self) -> &'static str {
        "icons/chevron-left.svg"
    }

    fn enabled(&self, cx: &App) -> bool {
        router::trail(cx).read(cx).can_go_back()
    }

    fn press(&self, _window: &mut Window, cx: &mut App) {
        router::back(cx);
    }
}

struct Forward;

impl Tool for Forward {
    fn label(&self) -> &'static str {
        "nav-forward"
    }

    fn icon(&self) -> &'static str {
        "icons/chevron-right.svg"
    }

    fn enabled(&self, cx: &App) -> bool {
        router::trail(cx).read(cx).can_go_forward()
    }

    fn press(&self, _window: &mut Window, cx: &mut App) {
        router::forward(cx);
    }
}

/// Reloads the current page. The title bar draws it, since it turns while the page reloads.
struct Refresh;

impl Tool for Refresh {
    fn label(&self) -> &'static str {
        "app-refresh"
    }

    fn icon(&self) -> &'static str {
        "icons/refresh-cw.svg"
    }

    fn pressable(&self) -> bool {
        false
    }
}

struct Fullscreen;

impl Tool for Fullscreen {
    fn label(&self) -> &'static str {
        "player-fullscreen"
    }

    fn icon(&self) -> &'static str {
        "icons/maximize.svg"
    }

    fn press(&self, window: &mut Window, cx: &mut App) {
        window.dispatch_action(Box::new(ToggleFullscreen), cx);
    }
}

/// Opens the always-on-top mini player window.
struct MiniPlayer;

impl Tool for MiniPlayer {
    fn label(&self) -> &'static str {
        "mini-player-new"
    }

    fn icon(&self) -> &'static str {
        "icons/picture-in-picture-2.svg"
    }

    fn press(&self, window: &mut Window, cx: &mut App) {
        window.dispatch_action(Box::new(OpenMiniPlayer), cx);
    }
}

/// A tab of the right panel, shown only while the window has room for the panel.
struct Side(SideTab);

impl Tool for Side {
    fn label(&self) -> &'static str {
        match self.0 {
            SideTab::Lyrics => "lyrics-title",
            SideTab::Queue => "queue-title",
            SideTab::Members => "members-title",
            SideTab::Comments => "comments-title",
        }
    }

    fn icon(&self) -> &'static str {
        match self.0 {
            SideTab::Lyrics => "icons/mic-vocal.svg",
            SideTab::Queue => "icons/list-music.svg",
            SideTab::Members => "icons/users-round-collaboration.svg",
            SideTab::Comments => "icons/message-circle.svg",
        }
    }

    /// Lyrics show while they are turned on, and comments only while the song playing can have
    /// any.
    fn present(&self, window: &Window, cx: &App) -> bool {
        let sonora = Sonora::global(cx);
        SidebarRight::available(window)
            && match self.0 {
                SideTab::Lyrics => sonora.settings.read(cx).lyrics_enabled(),
                SideTab::Comments => sonora.comments.read(cx).available(cx),
                SideTab::Queue | SideTab::Members => true,
            }
    }

    fn on(&self, cx: &App) -> Option<bool> {
        let settings = Sonora::global(cx).settings.read(cx);
        Some(settings.sidebar_right_open() && settings.sidebar_right_tab() == self.0)
    }

    fn follows_fullscreen(&self) -> bool {
        false
    }

    fn press(&self, window: &mut Window, cx: &mut App) {
        match self.0 {
            SideTab::Lyrics => window.dispatch_action(Box::new(ToggleLyrics), cx),
            SideTab::Queue => window.dispatch_action(Box::new(ToggleQueue), cx),
            SideTab::Members => window.dispatch_action(Box::new(ShowMembers), cx),
            SideTab::Comments => window.dispatch_action(Box::new(ToggleComments), cx),
        }
    }
}

/// Saves the song playing as a plain audio file with the on-demand managed yt-dlp, into the
/// configured download folder, so any media player plays it. Shows per-track state: a progress
/// ring while downloading (click to cancel), or opens the file if it was already saved.
struct Download;

impl Tool for Download {
    fn label(&self) -> &'static str {
        "download-title"
    }

    fn label_for(&self, cx: &App) -> &'static str {
        let sonora = Sonora::global(cx);
        let Some(track) = sonora.playback.read(cx).track() else {
            return "download-title";
        };
        let files = sonora.file_downloads.read(cx);
        if let Some(id) = track.provider_id()
            && (files.running(id) || files.queued(id))
        {
            return "download-cancel";
        }
        if files.existing_path(track, cx).is_some() {
            return "download-open";
        }
        "download-title"
    }

    fn icon(&self) -> &'static str {
        "icons/download.svg"
    }

    fn icon_for(&self, cx: &App) -> &'static str {
        let sonora = Sonora::global(cx);
        let Some(track) = sonora.playback.read(cx).track() else {
            return "icons/download.svg";
        };
        let files = sonora.file_downloads.read(cx);
        if let Some(id) = track.provider_id()
            && (files.running(id) || files.queued(id))
        {
            return "icons/download.svg";
        }
        if files.existing_path(track, cx).is_some() {
            return "icons/folder.svg";
        }
        "icons/download.svg"
    }

    fn progress(&self, cx: &App) -> Option<Option<f32>> {
        let sonora = Sonora::global(cx);
        let track = sonora.playback.read(cx).track()?;
        let id = track.provider_id()?;
        let files = sonora.file_downloads.read(cx);
        if files.running(id) {
            Some(files.fraction(id))
        } else if files.queued(id) {
            Some(None)
        } else {
            None
        }
    }

    /// Shows while the provider supports yt-dlp file downloads and the playing song is one of
    /// theirs. A local song has no provider to save from.
    fn present(&self, _window: &Window, cx: &App) -> bool {
        let sonora = Sonora::global(cx);
        sonora.file_downloads.read(cx).available(cx)
            && sonora
                .playback
                .read(cx)
                .track()
                .is_some_and(|track| track.provider_id().is_some())
    }

    /// Lit strictly for the currently playing track: active while downloading/queued or when
    /// already saved to disk.
    fn on(&self, cx: &App) -> Option<bool> {
        let sonora = Sonora::global(cx);
        let track = sonora.playback.read(cx).track()?;
        let id = track.provider_id()?;
        let files = sonora.file_downloads.read(cx);
        Some(files.running(id) || files.queued(id) || files.existing_path(track, cx).is_some())
    }

    fn selects(&self) -> bool {
        false
    }

    fn press(&self, _window: &mut Window, cx: &mut App) {
        let sonora = Sonora::global(cx);
        let Some(track) = sonora.playback.read(cx).track().cloned() else {
            return;
        };
        let file_downloads = sonora.file_downloads.clone();
        let active = track
            .provider_id()
            .is_some_and(|id| {
                let files = file_downloads.read(cx);
                files.running(id) || files.queued(id)
            });
        if !active
            && let Some(existing) = file_downloads.read(cx).existing_path(&track, cx)
        {
            reveal_in_folder(&existing);
            return;
        }
        file_downloads.update(cx, |files, cx| files.toggle(&track, cx));
    }
}

/// Opens the file manager showing `path` (or its parent folder on platforms without selection).
fn reveal_in_folder(path: &std::path::Path) {
    #[cfg(windows)]
    {
        let mut command = std::process::Command::new("explorer.exe");
        command.arg("/select,").arg(path);
        if let Err(error) = command.spawn() {
            log::warn!("downloads: cannot reveal {}: {error:#}", path.display());
            if let Some(parent) = path.parent() {
                let _ = open::that_detached(parent);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let target = path.parent().unwrap_or(path);
        if let Err(error) = open::that_detached(target) {
            log::warn!("downloads: cannot open {}: {error:#}", target.display());
        }
    }
}

/// The Sessions picker, which the player bar draws itself. It shows once there is something to
/// connect to, and is lit while a session, a Jam or playback elsewhere is on.
struct Sessions;

impl Tool for Sessions {
    fn label(&self) -> &'static str {
        "player-sessions"
    }

    fn icon(&self) -> &'static str {
        "icons/monitor-speaker.svg"
    }

    fn present(&self, _window: &Window, cx: &App) -> bool {
        let sonora = Sonora::global(cx);
        sonora.devices.read(cx).available() || sonora.listening.read(cx).available(cx)
    }

    fn follows_fullscreen(&self) -> bool {
        false
    }

    fn on(&self, cx: &App) -> Option<bool> {
        let sonora = Sonora::global(cx);
        let devices = sonora.devices.read(cx);
        let connect = devices.available();
        Some(
            sonora.listening.read(cx).room().is_some()
                || (connect && (devices.jam().is_some() || devices.elsewhere().is_some())),
        )
    }

    fn selects(&self) -> bool {
        false
    }

    fn pressable(&self) -> bool {
        false
    }
}

struct QuickSearch;

impl Tool for QuickSearch {
    fn label(&self) -> &'static str {
        "powerbar-title"
    }

    fn icon(&self) -> &'static str {
        "icons/rectangle-ellipsis.svg"
    }

    fn press(&self, window: &mut Window, cx: &mut App) {
        window.dispatch_action(Box::new(TogglePowerbar), cx);
    }
}

/// A rule between two items, which a slot draws as a line rather than a button.
struct Separator;

impl Tool for Separator {
    fn label(&self) -> &'static str {
        "panels-separator"
    }

    fn icon(&self) -> &'static str {
        "icons/minus.svg"
    }

    fn pressable(&self) -> bool {
        false
    }
}
