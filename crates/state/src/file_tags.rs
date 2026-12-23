//! Metadata tagging and cross-platform filename formatting for plain audio downloads.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result};
use image::codecs::jpeg::JpegEncoder;
use lofty::config::WriteOptions;
use lofty::file::{AudioFile as _, FileType, TaggedFileExt as _};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::{Accessor as _, ItemKey};
use lofty::probe::Probe;
use lofty::tag::Tag;
use lofty::tag::items::Timestamp;
use music::features::DownloadLayout;
use music::{Lyrics, Track};

/// Maximum cover art payload accepted when embedding artwork into a downloaded file.
const MAX_COVER_BYTES: usize = 8 * 1024 * 1024;
/// Timeout for fetching the track's cover image before saving text tags without it.
const COVER_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum length of a single sanitized path segment (in chars).
const MAX_SEGMENT_CHARS: usize = 100;

/// Builds the extensionless output path relative to the download folder according to `layout`.
pub(crate) fn stem_for(track: &Track, layout: DownloadLayout) -> PathBuf {
    let title = sanitize_segment(if track.name.trim().is_empty() {
        "Unknown Title"
    } else {
        track.name.trim()
    });
    let artist = sanitize_segment(if track.artists.trim().is_empty() {
        "Unknown Artist"
    } else {
        track.artists.trim()
    });
    match layout {
        DownloadLayout::ArtistTitle => {
            PathBuf::from(sanitize_segment(&format!("{artist} - {title}")))
        }
        DownloadLayout::Title => PathBuf::from(title),
        DownloadLayout::ArtistAlbumTrack => {
            let album = sanitize_segment(if track.album.trim().is_empty() {
                "Singles"
            } else {
                track.album.trim()
            });
            let file = match track.track_number {
                n if n > 0 => sanitize_segment(&format!("{n:02} - {title}")),
                _ => title,
            };
            PathBuf::from(artist).join(album).join(file)
        }
    }
}

/// Replaces characters disallowed on Windows/POSIX file systems, trims trailing dots/spaces,
/// avoids Windows reserved device names, and bounds length.
pub(crate) fn sanitize_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => ' ',
            c if (c as u32) < 32 => ' ',
            c => c,
        })
        .collect();
    // Collapse consecutive spaces into one.
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut name: String = collapsed.chars().take(MAX_SEGMENT_CHARS).collect();
    while name.ends_with('.') || name.ends_with(' ') {
        name.pop();
    }
    if name.is_empty() {
        return "Untitled".to_owned();
    }
    if is_windows_reserved(&name) {
        name.push('_');
    }
    name
}

fn is_windows_reserved(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let stem = upper.split('.').next().unwrap_or(&upper);
    matches!(
        stem,
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Downloads cover art (if `track.cover` is set) and writes all available `Track` metadata (plus
/// optional synced/plain lyrics as LRC text) into `path` using `lofty`. WebP covers (commonly
/// served by YouTube Music) are transcoded to JPEG so Windows Explorer and hardware/media players
/// display them cleanly. Returns `Ok(())` without failing when the container doesn't support
/// tagging (such as `.webm`).
pub(crate) async fn embed(path: PathBuf, track: Track, lyrics: Option<Lyrics>) -> Result<()> {
    let cover_bytes = match track.cover.as_deref() {
        Some(url) if url.starts_with("http://") || url.starts_with("https://") => {
            let upgraded = upgrade_cover_url(url);
            fetch_cover(&upgraded, url).await
        }
        _ => None,
    };
    let lrc = lyrics.as_ref().and_then(format_lyrics);
    tokio::task::spawn_blocking(move || {
        let cover = cover_bytes
            .and_then(|(bytes, content_type)| normalize_cover(bytes, content_type.as_deref()));
        write_tags(&path, &track, cover, lrc.as_deref())
    })
    .await
    .context("tag writing task panicked")?
}

/// Formats `music::Lyrics` into standard LRC (`[mm:ss.xx]line`) for synced lyrics or trimmed
/// plain text for unsynced lyrics.
pub(crate) fn format_lyrics(lyrics: &Lyrics) -> Option<String> {
    match lyrics {
        Lyrics::Synced { lines } => {
            if lines.is_empty() {
                return None;
            }
            let mut out = String::new();
            for line in lines.iter() {
                let ms = line.start.as_millis();
                let mins = ms / 60_000;
                let secs = (ms / 1_000) % 60;
                let hundredths = (ms % 1_000) / 10;
                let text = line.text.trim();
                use std::fmt::Write as _;
                let _ = writeln!(&mut out, "[{mins:02}:{secs:02}.{hundredths:02}]{text}");
            }
            let trimmed = out.trim_end();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Lyrics::Plain { text, .. } => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
    }
}

/// Upgrades small Google/YouTube Music thumbnail URLs (like `=w120-h120`) to a crisp 600×600
/// square JPEG cover when possible.
fn upgrade_cover_url(url: &str) -> String {
    if !(url.contains("googleusercontent.com") || url.contains("ggpht.com")) {
        return url.to_owned();
    }
    match url.rsplit_once('=') {
        Some((base, suffix)) if suffix.starts_with('w') || suffix.starts_with('s') => {
            format!("{base}=w600-h600-l90-rj")
        }
        _ => url.to_owned(),
    }
}

async fn fetch_cover(preferred: &str, fallback: &str) -> Option<(Vec<u8>, Option<String>)> {
    let client = reqwest::Client::builder()
        .timeout(COVER_TIMEOUT)
        .build()
        .ok()?;
    let urls: &[&str] = match preferred == fallback {
        true => &[fallback],
        false => &[preferred, fallback],
    };
    for url in urls {
        match client.get(*url).send().await {
            Ok(response) => match response.error_for_status() {
                Ok(ok) => {
                    let content_type = ok
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    match ok.bytes().await {
                        Ok(bytes) if !bytes.is_empty() && bytes.len() <= MAX_COVER_BYTES => {
                            return Some((bytes.to_vec(), content_type));
                        }
                        Ok(bytes) => {
                            log::warn!(
                                "downloads: skipping cover art of unexpected size ({} bytes)",
                                bytes.len()
                            );
                        }
                        Err(error) => {
                            log::warn!("downloads: failed reading cover art from {url}: {error}");
                        }
                    }
                }
                Err(error) => {
                    log::warn!("downloads: cover art request failed for {url}: {error}");
                }
            },
            Err(error) => {
                log::warn!("downloads: cannot reach cover art at {url}: {error}");
            }
        }
    }
    None
}

/// Keeps JPEG and PNG bytes as-is, and transcodes WebP (or any other image format `image` reads)
/// into high-quality JPEG so every media player and Windows Explorer renders the embedded cover.
fn normalize_cover(bytes: Vec<u8>, content_type: Option<&str>) -> Option<(Vec<u8>, MimeType)> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some((bytes, MimeType::Jpeg));
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some((bytes, MimeType::Png));
    }
    match image::load_from_memory(&bytes) {
        Ok(decoded) => {
            let rgb = decoded.to_rgb8();
            let mut out = Vec::new();
            let mut cursor = Cursor::new(&mut out);
            let mut encoder = JpegEncoder::new_with_quality(&mut cursor, 92);
            if let Err(error) = encoder.encode_image(&rgb) {
                log::warn!("downloads: cannot encode cover art as JPEG: {error}");
                return None;
            }
            Some((out, MimeType::Jpeg))
        }
        Err(error) => {
            let ct = content_type.unwrap_or("unknown");
            log::warn!("downloads: cannot decode cover art ({ct}): {error}");
            None
        }
    }
}

fn write_tags(
    path: &Path,
    track: &Track,
    cover: Option<(Vec<u8>, MimeType)>,
    lyrics: Option<&str>,
) -> Result<()> {
    let mut tagged = Probe::open(path)
        .with_context(|| format!("cannot open {} for tagging", path.display()))?
        .read()
        .with_context(|| format!("cannot read {} for tagging", path.display()))?;

    let file_type = tagged.file_type();
    if !matches!(
        file_type,
        FileType::Mp4
            | FileType::Opus
            | FileType::Vorbis
            | FileType::Flac
            | FileType::Mpeg
            | FileType::Wav
            | FileType::Aiff
            | FileType::Aac
    ) {
        log::info!(
            "downloads: skipping metadata tags for unsupported container {file_type:?} ({})",
            path.display()
        );
        return Ok(());
    }

    let tag_type = file_type.primary_tag_type();
    if tagged.tag(tag_type).is_none() {
        tagged.insert_tag(Tag::new(tag_type));
    }
    let Some(tag) = tagged.tag_mut(tag_type) else {
        return Ok(());
    };

    if !track.name.trim().is_empty() {
        tag.set_title(track.name.trim().to_owned());
    }
    if !track.artists.trim().is_empty() {
        tag.set_artist(track.artists.trim().to_owned());
    }
    if !track.album.trim().is_empty() {
        tag.set_album(track.album.trim().to_owned());
    }
    if !track.album_artist.trim().is_empty() {
        tag.insert_text(ItemKey::AlbumArtist, track.album_artist.trim().to_owned());
    }
    if track.track_number > 0 {
        tag.set_track(track.track_number);
    }
    if track.disc_number > 0 {
        tag.set_disk(track.disc_number);
    }
    if let Some(release) = track.release_date {
        let (year, month, day) = release.parts();
        if let Ok(year) = u16::try_from(year) {
            tag.set_date(Timestamp {
                year,
                month,
                day,
                hour: None,
                minute: None,
                second: None,
            });
        }
    }
    if !track.genres.is_empty() {
        tag.set_genre(track.genres.join(", "));
    }
    if let Some(lyrics_text) = lyrics {
        tag.insert_text(ItemKey::Lyrics, lyrics_text.to_owned());
    }
    if let Some((data, mime)) = cover {
        tag.remove_picture_type(PictureType::CoverFront);
        let picture = Picture::unchecked(data)
            .pic_type(PictureType::CoverFront)
            .mime_type(mime)
            .build();
        tag.push_picture(picture);
    }

    tagged
        .save_to_path(path, WriteOptions::default())
        .with_context(|| format!("cannot save tags into {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_windows_forbidden_chars_and_reserved_names() {
        assert_eq!(sanitize_segment("AC/DC: Live *2024*?"), "AC DC Live 2024");
        assert_eq!(sanitize_segment("CON"), "CON_");
        assert_eq!(sanitize_segment("  trailing...  "), "trailing");
        assert_eq!(sanitize_segment("   "), "Untitled");
    }

    #[test]
    fn formats_synced_lyrics_as_lrc() {
        use music::LyricsLine;
        use std::sync::Arc;
        let lyrics = Lyrics::Synced {
            lines: Arc::from([
                LyricsLine {
                    start: Duration::from_millis(12_340),
                    text: "Hello world".to_owned(),
                    ..Default::default()
                },
                LyricsLine {
                    start: Duration::from_millis(75_050),
                    text: "Second line".to_owned(),
                    ..Default::default()
                },
            ]),
        };
        assert_eq!(
            format_lyrics(&lyrics).as_deref(),
            Some("[00:12.34]Hello world\n[01:15.05]Second line")
        );
    }
}
