//! Fetching a track as a plain audio file with an on-demand managed yt-dlp, so the app binary
//! stays small and yt-dlp updates independently of Sonora releases.
//!
//! Resolution order for the executable:
//! 1. `SONORA_YTDLP` environment variable (never auto-updated).
//! 2. Sonora's managed copy under `<data_local>/sonora/yt-dlp/` (downloaded on demand from
//!    GitHub Releases and verified against `SHA2-256SUMS`).
//! 3. `yt-dlp` on `PATH` (never auto-updated), used when the platform has no official asset or
//!    the user installed their own copy before Sonora fetched one.
//!
//! Each download supports clean cancellation (killing the full process tree on Windows so
//! PyInstaller child processes are not orphaned), `.part`/`.ytdl` cleanup, error classification,
//! and one automatic update + retry when YouTube changes break an outdated managed build.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use music::Fraction;
use music::features::{
    DownloadFormat, FileDownloadRequest, YtDlpDownloads, YtDlpFailure, YtDlpStatus, YtDlpUpdate,
};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, oneshot};

use crate::YouTubeClient;

/// Official GitHub Releases endpoints for yt-dlp.
const LATEST_API: &str = "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest";
const LATEST_DOWNLOAD: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download";
/// User-Agent sent to GitHub API (GitHub rejects requests without one).
const USER_AGENT: &str = concat!("sonora/", env!("CARGO_PKG_VERSION"));
/// Prefix marking progress lines printed by yt-dlp's `--progress-template`.
const PROGRESS_MARK: &str = "sonora ";
/// How many trailing stderr lines to keep for diagnostics and error classification.
const COMPLAINT_LINES: usize = 16;
/// Timeouts for metadata checks and binary downloads.
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// Maximum yt-dlp binary size accepted (safety ceiling: 128 MiB).
const MAX_BINARY_BYTES: usize = 128 * 1024 * 1024;
/// Windows flag preventing console windows flashing when spawning helpers.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Serializes on-demand installs and updates so concurrent downloads never race on disk.
fn install_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Which executable was selected and whether Sonora owns (and may update) it.
#[derive(Clone, Debug)]
struct ResolvedBinary {
    path: PathBuf,
    managed: bool,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
}

#[async_trait]
impl YtDlpDownloads for YouTubeClient {
    async fn download_file(
        &self,
        request: FileDownloadRequest,
        progress: Fraction,
        cancel: oneshot::Receiver<()>,
    ) -> Result<PathBuf> {
        download_with_retry(request, progress, cancel).await
    }

    async fn status(&self) -> YtDlpStatus {
        current_status().await
    }

    async fn check_update(&self) -> Result<YtDlpUpdate> {
        check_latest_update().await
    }

    async fn install_or_update(&self) -> Result<String> {
        let _guard = install_lock().lock().await;
        install_managed().await
    }

    async fn install_deno(&self) -> Result<String> {
        let _guard = install_lock().lock().await;
        install_managed_deno().await
    }
}

/// Where `ffmpeg` (and `ffprobe`) was found.
#[derive(Clone, Debug)]
enum FfmpegLocation {
    /// Available directly on `PATH` — omit `--ffmpeg-location` so yt-dlp locates both `ffmpeg`
    /// and `ffprobe` itself.
    OnPath,
    /// Installed inside Sonora's managed folder — pass the folder path to `--ffmpeg-location`.
    Folder(PathBuf),
}

/// Downloads a track, automatically updating Sonora's managed yt-dlp once and retrying if the
/// failure looks like an outdated extractor.
async fn download_with_retry(
    request: FileDownloadRequest,
    progress: Fraction,
    mut cancel: oneshot::Receiver<()>,
) -> Result<PathBuf> {
    let ffmpeg = find_ffmpeg().await;
    if request.format.needs_ffmpeg() && ffmpeg.is_none() {
        return Err(YtDlpFailure::MissingFfmpeg.into());
    }

    let binary = ensure_binary().await?;
    let outcome = run_download(
        &binary,
        &request,
        ffmpeg.as_ref(),
        false,
        &progress,
        &mut cancel,
    )
    .await;

    // Retry once on transient network drops or empty/corrupt files before giving up.
    let outcome = match outcome {
        Err(ref error)
            if matches!(
                error.downcast_ref::<YtDlpFailure>(),
                Some(YtDlpFailure::Network(_))
            ) =>
        {
            tokio::select! {
                _ = &mut cancel => return Err(YtDlpFailure::Cancelled.into()),
                _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
            }
            log::warn!("yt-dlp: transient network error ({error:#}), retrying once");
            progress.set(0.);
            run_download(
                &binary,
                &request,
                ffmpeg.as_ref(),
                false,
                &progress,
                &mut cancel,
            )
            .await
        }
        other => other,
    };

    // For M4A we always try the native AAC stream first (zero ffmpeg needed). Only if YouTube
    // didn't offer a native M4A stream and ffmpeg is installed do we fall back to transcoding.
    let outcome = match outcome {
        Err(ref error)
            if request.format == DownloadFormat::M4a
                && ffmpeg.is_some()
                && !matches!(
                    error.downcast_ref::<YtDlpFailure>(),
                    Some(YtDlpFailure::Cancelled | YtDlpFailure::OutdatedExtractor(_))
                ) =>
        {
            if cancel.try_recv().is_ok() {
                return Err(YtDlpFailure::Cancelled.into());
            }
            log::warn!("yt-dlp: native M4A unavailable ({error:#}), retrying with ffmpeg");
            progress.set(0.);
            run_download(
                &binary,
                &request,
                ffmpeg.as_ref(),
                true,
                &progress,
                &mut cancel,
            )
            .await
        }
        other => other,
    };

    match outcome {
        Err(ref error)
            if binary.managed
                && matches!(
                    error.downcast_ref::<YtDlpFailure>(),
                    Some(YtDlpFailure::OutdatedExtractor(_))
                ) =>
        {
            if cancel.try_recv().is_ok() {
                return Err(YtDlpFailure::Cancelled.into());
            }
            log::warn!("yt-dlp: extractor looks outdated, updating managed binary and retrying");
            let updated = {
                let _guard = install_lock().lock().await;
                install_managed().await
            };
            if let Err(update_error) = updated {
                log::warn!("yt-dlp: automatic update failed: {update_error:#}");
                return outcome;
            }
            progress.set(0.);
            run_download(
                &binary,
                &request,
                ffmpeg.as_ref(),
                false,
                &progress,
                &mut cancel,
            )
            .await
        }
        other => other,
    }
}

/// Spawns yt-dlp once for `request` and monitors stdout/stderr alongside `cancel`.
async fn run_download(
    binary: &ResolvedBinary,
    request: &FileDownloadRequest,
    ffmpeg: Option<&FfmpegLocation>,
    force_transcode: bool,
    progress: &Fraction,
    cancel: &mut oneshot::Receiver<()>,
) -> Result<PathBuf> {
    let output_path = request.folder.join(&request.stem);
    let parent = output_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(&request.folder);
    let file_stem = output_path
        .file_name()
        .context("output filename is empty")?
        .to_string_lossy()
        .to_string();

    tokio::fs::create_dir_all(parent)
        .await
        .context("cannot create the download folder")?;

    let expected_ext = request.format.ext();
    if let Some(ext) = expected_ext {
        let existing = parent.join(format!("{file_stem}.{ext}"));
        if tokio::fs::try_exists(&existing).await.unwrap_or(false) {
            progress.set(1.);
            return Ok(existing);
        }
    }

    let template = format!("{file_stem}.%(ext)s");
    let url = format!("https://music.youtube.com/watch?v={}", request.track_id);

    let mut command = new_command(&binary.path);
    command
        .arg("--ignore-config")
        .arg("--no-warnings")
        .arg("--no-playlist")
        .arg("--no-overwrites")
        .arg("--newline")
        .arg("--no-simulate")
        .arg("--no-mtime")
        .args(format_args(request.format, force_transcode));
    if let Some(FfmpegLocation::Folder(dir)) = ffmpeg {
        command.arg("--ffmpeg-location").arg(dir);
    }
    if let Some(deno_path) = managed_deno_if_present().await {
        command
            .arg("--js-runtimes")
            .arg(format!("deno:{}", deno_path.display()));
    }
    command
        .arg("-o")
        .arg(&template)
        .arg("--paths")
        .arg(parent)
        .arg("--progress-template")
        .arg(format!(
            "download:{PROGRESS_MARK}%(progress.downloaded_bytes)s %(progress.total_bytes)s"
        ))
        .arg("--print")
        .arg("after_move:filepath")
        .arg("--")
        .arg(&url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = command
        .spawn()
        .with_context(|| format!("cannot run yt-dlp at {}", binary.path.display()))?;
    let pid = child.id();

    let said_task = tokio::spawn(read_complaints(child.stderr.take()));
    let mut stdout = BufReader::new(
        child
            .stdout
            .take()
            .context("yt-dlp keeps its progress hidden")?,
    );

    let mut saved: Option<PathBuf> = None;
    let mut line = String::new();
    let mut cancelled = false;

    loop {
        line.clear();
        tokio::select! {
            biased;
            _ = &mut *cancel => {
                cancelled = true;
                break;
            }
            read = stdout.read_line(&mut line) => {
                let bytes = read.context("cannot read what yt-dlp prints")?;
                if bytes == 0 {
                    break;
                }
                let trimmed = line.trim_end();
                match trimmed.strip_prefix(PROGRESS_MARK) {
                    Some(report) => report_progress(report, progress),
                    None => {
                        if !trimmed.starts_with('[') && !trimmed.is_empty() {
                            saved = Some(PathBuf::from(trimmed));
                        }
                    }
                }
            }
        }
    }

    if cancelled {
        terminate_tree(&mut child, pid).await;
        let _ = child.wait().await;
        said_task.abort();
        cleanup_partials(parent, &file_stem).await;
        return Err(YtDlpFailure::Cancelled.into());
    }

    let status = child.wait().await.context("yt-dlp went away")?;
    let said = said_task.await.unwrap_or_default();

    if status.success() {
        let candidate =
            saved.or_else(|| expected_ext.map(|ext| parent.join(format!("{file_stem}.{ext}"))));
        if let Some(path) = candidate {
            match tokio::fs::metadata(&path).await {
                Ok(meta) if meta.len() > 0 => {
                    progress.set(1.);
                    return Ok(path);
                }
                Ok(_) => {
                    let _ = tokio::fs::remove_file(&path).await;
                    return Err(YtDlpFailure::Network(
                        "downloaded file was empty (0 bytes)".to_owned(),
                    )
                    .into());
                }
                Err(_) => {}
            }
        }
    }

    Err(classify_error(&said).into())
}

/// Returns the yt-dlp binary arguments for choosing/converting `format`.
/// For [`DownloadFormat::M4a`], prefers the native AAC stream with zero post-processing unless
/// `force_transcode` is set for the fallback attempt.
fn format_args(format: DownloadFormat, force_transcode: bool) -> Vec<&'static str> {
    match format {
        DownloadFormat::Original => vec!["-f", "bestaudio/best"],
        DownloadFormat::M4a => {
            if force_transcode {
                vec![
                    "-f",
                    "bestaudio/best",
                    "--extract-audio",
                    "--audio-format",
                    "m4a",
                ]
            } else {
                vec!["-f", "bestaudio[ext=m4a]/bestaudio[acodec^=mp4a]"]
            }
        }
        DownloadFormat::Opus => vec![
            "-f",
            "bestaudio[acodec=opus]/bestaudio/best",
            "--extract-audio",
            "--audio-format",
            "opus",
        ],
        DownloadFormat::Mp3 => vec![
            "-f",
            "bestaudio/best",
            "--extract-audio",
            "--audio-format",
            "mp3",
            "--audio-quality",
            "0",
        ],
        DownloadFormat::Flac => vec![
            "-f",
            "bestaudio/best",
            "--extract-audio",
            "--audio-format",
            "flac",
        ],
    }
}

/// Kills the yt-dlp process and, on Windows, its entire child process tree so PyInstaller's
/// unpacked Python process does not survive cancellation.
async fn terminate_tree(child: &mut tokio::process::Child, pid: Option<u32>) {
    #[cfg(windows)]
    {
        if let Some(pid) = pid {
            let _ = new_command("taskkill")
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
    let _ = child.kill().await;
}

/// Deletes leftover `.part`, `.ytdl` and temporary files matching `file_stem` inside `folder`.
async fn cleanup_partials(folder: &Path, file_stem: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(folder).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(file_stem) {
            continue;
        }
        let remainder = &name[file_stem.len()..];
        let is_temp = remainder.starts_with('.')
            && (name.ends_with(".part") || name.ends_with(".ytdl") || remainder.contains(".temp."));
        if is_temp {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// Resolves an existing yt-dlp binary, or downloads the managed one on demand if none exists.
async fn ensure_binary() -> Result<ResolvedBinary> {
    if let Some(found) = resolve_existing().await {
        return Ok(found);
    }
    let _guard = install_lock().lock().await;
    if let Some(found) = resolve_existing().await {
        return Ok(found);
    }
    if release_asset().is_none() {
        return Err(YtDlpFailure::NotInstalled.into());
    }
    install_managed().await?;
    Ok(ResolvedBinary {
        path: managed_binary(),
        managed: true,
    })
}

/// Looks up an already-available yt-dlp without downloading anything.
async fn resolve_existing() -> Option<ResolvedBinary> {
    if let Some(named) = std::env::var_os("SONORA_YTDLP") {
        let path = PathBuf::from(named);
        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Some(ResolvedBinary {
                path,
                managed: false,
            });
        }
    }
    let managed = managed_binary();
    if tokio::fs::try_exists(&managed).await.unwrap_or(false) {
        return Some(ResolvedBinary {
            path: managed,
            managed: true,
        });
    }
    if probe_command(Path::new("yt-dlp"), &["--version"])
        .await
        .is_some()
    {
        return Some(ResolvedBinary {
            path: PathBuf::from("yt-dlp"),
            managed: false,
        });
    }
    None
}

/// Reports the status of yt-dlp, ffmpeg and JS runtimes without hitting the network.
async fn current_status() -> YtDlpStatus {
    let resolved = resolve_existing().await;
    let (version, managed) = match resolved {
        Some(binary) => {
            let version = match binary.managed {
                true => read_cached_version(&binary.path).await,
                false => probe_command(&binary.path, &["--version"]).await,
            };
            (version, binary.managed)
        }
        None => (None, true),
    };
    let ffmpeg = find_ffmpeg().await.is_some();
    let js_runtime = find_js_runtime().await;
    YtDlpStatus {
        version,
        managed,
        ffmpeg,
        js_runtime,
    }
}

/// Queries GitHub Releases for the latest yt-dlp version tag and compares it to what is installed.
async fn check_latest_update() -> Result<YtDlpUpdate> {
    let status = current_status().await;
    let latest = fetch_latest_tag().await?;
    let current = status.version;
    if current.as_deref() == Some(latest.as_str()) {
        Ok(YtDlpUpdate::UpToDate { version: latest })
    } else {
        Ok(YtDlpUpdate::Available { current, latest })
    }
}

/// Downloads the official yt-dlp asset for this platform, verifies its SHA-256 against
/// `SHA2-256SUMS`, writes it atomically into Sonora's data directory, and records its version.
async fn install_managed() -> Result<String> {
    let asset = release_asset().context(
        "no official yt-dlp binary is published for this platform; install yt-dlp on PATH",
    )?;

    let client = http_client(DOWNLOAD_TIMEOUT)?;
    let sums_url = format!("{LATEST_DOWNLOAD}/SHA2-256SUMS");
    let sums_text = client
        .get(&sums_url)
        .send()
        .await
        .context("cannot fetch yt-dlp checksums")?
        .error_for_status()
        .context("GitHub refused the yt-dlp checksum request")?
        .text()
        .await
        .context("cannot read yt-dlp checksums")?;

    let expected_sha = parse_sha256_sum(&sums_text, asset)
        .with_context(|| format!("checksum for {asset} not found in SHA2-256SUMS"))?;

    let asset_url = format!("{LATEST_DOWNLOAD}/{asset}");
    let bytes = client
        .get(&asset_url)
        .send()
        .await
        .context("cannot download yt-dlp")?
        .error_for_status()
        .context("GitHub refused the yt-dlp download")?
        .bytes()
        .await
        .context("cannot read the yt-dlp download")?;

    if bytes.is_empty() || bytes.len() > MAX_BINARY_BYTES {
        bail!(
            "downloaded yt-dlp binary has an unexpected size ({} bytes)",
            bytes.len()
        );
    }

    let actual_sha = hex_sha256(&bytes);
    if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
        bail!("yt-dlp SHA-256 verification failed (expected {expected_sha}, got {actual_sha})");
    }

    let dir = managed_dir();
    tokio::fs::create_dir_all(&dir)
        .await
        .context("cannot create the yt-dlp folder")?;

    let target = managed_binary();
    let staging = dir.join(format!("{}.{}.tmp", executable_name(), fastrand::u64(..)));
    tokio::fs::write(&staging, &bytes)
        .await
        .context("cannot write yt-dlp to disk")?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tokio::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))
            .await
            .context("cannot make yt-dlp executable")?;
    }

    if let Err(error) = tokio::fs::rename(&staging, &target).await {
        let _ = tokio::fs::remove_file(&staging).await;
        return Err(error).context("cannot move yt-dlp into place");
    }

    let version = probe_command(&target, &["--version"])
        .await
        .unwrap_or_else(|| "unknown".to_owned());
    let _ = tokio::fs::write(dir.join("version.txt"), format!("{version}\n")).await;
    let _ = tokio::fs::write(dir.join("sha256.txt"), format!("{actual_sha}\n")).await;
    log::info!(
        "yt-dlp: installed managed build {version} at {}",
        target.display()
    );
    Ok(version)
}

async fn fetch_latest_tag() -> Result<String> {
    let client = http_client(CHECK_TIMEOUT)?;
    let bytes = client
        .get(LATEST_API)
        .send()
        .await
        .context("cannot check GitHub for the latest yt-dlp release")?
        .error_for_status()
        .context("GitHub refused the yt-dlp release check")?
        .bytes()
        .await
        .context("cannot read the yt-dlp release response")?;
    let release: GitHubRelease =
        serde_json::from_slice(&bytes).context("cannot parse the yt-dlp release response")?;
    let tag = release.tag_name.trim().to_owned();
    if tag.is_empty() {
        bail!("GitHub returned an empty yt-dlp release tag");
    }
    Ok(tag)
}

fn http_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(timeout)
        .build()
        .context("cannot build HTTP client for yt-dlp")
}

/// Reads cached `version.txt` if present, otherwise runs `yt-dlp --version` and caches it.
async fn read_cached_version(binary: &Path) -> Option<String> {
    let version_file = managed_dir().join("version.txt");
    if let Ok(text) = tokio::fs::read_to_string(&version_file).await {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let version = probe_command(binary, &["--version"]).await?;
    let _ = tokio::fs::write(version_file, format!("{version}\n")).await;
    Some(version)
}

/// Finds `ffmpeg` in Sonora's tool folder or on `PATH`.
async fn find_ffmpeg() -> Option<FfmpegLocation> {
    let dir = managed_dir();
    let local_name = match cfg!(windows) {
        true => "ffmpeg.exe",
        false => "ffmpeg",
    };
    let local = dir.join(local_name);
    if tokio::fs::try_exists(&local).await.unwrap_or(false) {
        return Some(FfmpegLocation::Folder(dir));
    }
    probe_command(Path::new("ffmpeg"), &["-version"])
        .await
        .map(|_| FfmpegLocation::OnPath)
}

/// Finds a supported JS runtime (`deno` in Sonora's tool folder, or `deno`/`node` on `PATH`).
async fn find_js_runtime() -> Option<String> {
    if managed_deno_if_present().await.is_some() {
        return Some("deno".to_owned());
    }
    for candidate in ["deno", "node"] {
        if probe_command(Path::new(candidate), &["--version"])
            .await
            .is_some()
        {
            return Some(candidate.to_owned());
        }
    }
    None
}

async fn managed_deno_if_present() -> Option<PathBuf> {
    let name = match cfg!(windows) {
        true => "deno.exe",
        false => "deno",
    };
    let path = managed_dir().join(name);
    tokio::fs::try_exists(&path)
        .await
        .unwrap_or(false)
        .then_some(path)
}

/// Official Deno release archive name for this OS and architecture.
fn deno_asset() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("deno-x86_64-pc-windows-msvc.zip"),
        ("windows", "aarch64") => Some("deno-aarch64-pc-windows-msvc.zip"),
        ("linux", "x86_64") => Some("deno-x86_64-unknown-linux-gnu.zip"),
        ("linux", "aarch64") => Some("deno-aarch64-unknown-linux-gnu.zip"),
        ("macos", "x86_64") => Some("deno-x86_64-apple-darwin.zip"),
        ("macos", "aarch64") => Some("deno-aarch64-apple-darwin.zip"),
        _ => None,
    }
}

/// Downloads the official Deno JS runtime zip into Sonora's managed tool folder and extracts it.
async fn install_managed_deno() -> Result<String> {
    let asset = deno_asset().context(
        "no official Deno build is published for this platform; install Deno or Node.js on PATH",
    )?;
    let url = format!("https://github.com/denoland/deno/releases/latest/download/{asset}");
    let client = http_client(DOWNLOAD_TIMEOUT)?;
    let bytes = client
        .get(&url)
        .send()
        .await
        .context("cannot download Deno")?
        .error_for_status()
        .context("GitHub refused the Deno download")?
        .bytes()
        .await
        .context("cannot read the Deno archive")?;
    if bytes.is_empty() {
        bail!("downloaded Deno archive was empty");
    }

    let dir = managed_dir();
    tokio::fs::create_dir_all(&dir)
        .await
        .context("cannot create the tool folder for Deno")?;
    let archive = dir.join(format!("deno-{}.zip", fastrand::u64(..)));
    tokio::fs::write(&archive, &bytes)
        .await
        .context("cannot write the Deno archive")?;

    let extracted = {
        #[cfg(windows)]
        {
            let script = format!(
                "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
                archive.display().to_string().replace('\'', "''"),
                dir.display().to_string().replace('\'', "''"),
            );
            new_command("powershell")
                .args(["-NoProfile", "-Command", &script])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .await
        }
        #[cfg(not(windows))]
        {
            new_command("unzip")
                .args([
                    "-o",
                    &archive.to_string_lossy(),
                    "-d",
                    &dir.to_string_lossy(),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .await
        }
    };
    let _ = tokio::fs::remove_file(&archive).await;
    let output = extracted.context("cannot extract the Deno archive")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("cannot extract Deno: {}", stderr.trim());
    }

    let target = managed_deno_if_present()
        .await
        .context("Deno binary was missing after extraction")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tokio::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
            .await
            .context("cannot make Deno executable")?;
    }
    let version = probe_command(&target, &["--version"])
        .await
        .unwrap_or_else(|| "installed".to_owned());
    log::info!(
        "yt-dlp: installed managed Deno ({version}) at {}",
        target.display()
    );
    Ok(version)
}

async fn probe_command(program: &Path, args: &[&str]) -> Option<String> {
    let output = new_command(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let first_line = text.lines().next()?.trim();
    (!first_line.is_empty()).then(|| first_line.to_owned())
}

fn new_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[cfg(windows)]
    {
        let mut command = Command::new(program);
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    {
        Command::new(program)
    }
}

fn managed_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("sonora")
        .join("yt-dlp")
}

fn managed_binary() -> PathBuf {
    managed_dir().join(executable_name())
}

fn executable_name() -> &'static str {
    match cfg!(windows) {
        true => "yt-dlp.exe",
        false => "yt-dlp",
    }
}

/// Official yt-dlp release asset name for this OS and CPU architecture.
fn release_asset() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("yt-dlp_linux"),
        ("linux", "aarch64") => Some("yt-dlp_linux_aarch64"),
        ("macos", "x86_64" | "aarch64") => Some("yt-dlp_macos"),
        ("windows", "x86_64") => Some("yt-dlp.exe"),
        ("windows", "aarch64") => Some("yt-dlp_arm64.exe"),
        _ => None,
    }
}

fn parse_sha256_sum(sums: &str, asset: &str) -> Option<String> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        let name = name.trim_start_matches('*');
        if name == asset && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Reads `progress` from a template line: `<downloaded_bytes> <total_bytes>`.
fn report_progress(report: &str, progress: &Fraction) {
    let Some((taken, total)) = report.trim().split_once(' ') else {
        return;
    };
    let (Ok(taken), Ok(total)) = (taken.parse::<f64>(), total.parse::<f64>()) else {
        return;
    };
    if total > 0. {
        progress.set((taken / total).clamp(0., 1.) as f32);
    }
}

/// Keeps the last [`COMPLAINT_LINES`] stderr lines for diagnostics and classification.
async fn read_complaints(stderr: Option<tokio::process::ChildStderr>) -> String {
    let Some(stderr) = stderr else {
        return String::new();
    };
    let mut kept: VecDeque<String> = VecDeque::new();
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim_end();
                if !trimmed.is_empty() {
                    kept.push_back(trimmed.to_owned());
                    if kept.len() > COMPLAINT_LINES {
                        kept.pop_front();
                    }
                }
            }
        }
    }
    kept.into_iter().collect::<Vec<_>>().join("\n")
}

/// Maps raw yt-dlp stderr to a typed [`YtDlpFailure`].
fn classify_error(stderr: &str) -> YtDlpFailure {
    let lower = stderr.to_ascii_lowercase();
    let summary = match stderr.trim().is_empty() {
        true => "yt-dlp said nothing".to_owned(),
        false => stderr.trim().to_owned(),
    };

    if lower.contains("ffprobe and ffmpeg not found")
        || lower.contains("ffmpeg not found")
        || lower.contains("ffprobe not found")
        || lower.contains("ffmpeg is not installed")
    {
        return YtDlpFailure::MissingFfmpeg;
    }
    if lower.contains("javascript runtime")
        || lower.contains("no supported javascript runtime")
        || lower.contains("signature solving failed") && lower.contains("deno")
    {
        return YtDlpFailure::MissingJsRuntime(summary);
    }
    if lower.contains("unable to extract")
        || lower.contains("nsig extraction failed")
        || lower.contains("player response")
        || lower.contains("sabr streaming")
        || lower.contains("update yt-dlp")
        || lower.contains("please report this issue")
    {
        return YtDlpFailure::OutdatedExtractor(summary);
    }
    if lower.contains("http error 429")
        || lower.contains("too many requests")
        || lower.contains("http error 403")
        || lower.contains("sign in to confirm you're not a bot")
    {
        return YtDlpFailure::RateLimited(summary);
    }
    if lower.contains("video unavailable")
        || lower.contains("private video")
        || lower.contains("members-only")
        || lower.contains("not available in your country")
        || lower.contains("age-restricted")
        || lower.contains("confirm your age")
        || lower.contains("copyright")
    {
        return YtDlpFailure::Unavailable(summary);
    }
    if lower.contains("connection")
        || lower.contains("timed out")
        || lower.contains("name or service not known")
        || lower.contains("failed to resolve")
        || lower.contains("network is unreachable")
    {
        return YtDlpFailure::Network(summary);
    }
    YtDlpFailure::Other(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sha256_sums_with_and_without_binary_marker() {
        let hash = "a".repeat(64);
        let sums = format!("0123  other_file\n{hash}  *yt-dlp.exe\n");
        assert_eq!(parse_sha256_sum(&sums, "yt-dlp.exe"), Some(hash));
        assert_eq!(parse_sha256_sum(&sums, "missing.exe"), None);
    }

    #[test]
    fn classifies_common_ytdlp_errors() {
        assert_eq!(
            classify_error("ERROR: Postprocessing: ffprobe and ffmpeg not found."),
            YtDlpFailure::MissingFfmpeg
        );
        assert!(matches!(
            classify_error("ERROR: [youtube] abc: Unable to extract signature"),
            YtDlpFailure::OutdatedExtractor(_)
        ));
        assert!(matches!(
            classify_error("ERROR: [youtube] abc: HTTP Error 403: Forbidden"),
            YtDlpFailure::RateLimited(_)
        ));
        assert!(matches!(
            classify_error("ERROR: [youtube] abc: Video unavailable"),
            YtDlpFailure::Unavailable(_)
        ));
        assert!(matches!(
            classify_error("ERROR: [youtube] abc: No supported JavaScript runtime"),
            YtDlpFailure::MissingJsRuntime(_)
        ));
    }

    #[test]
    fn m4a_without_ffmpeg_uses_native_stream() {
        let args = format_args(DownloadFormat::M4a, false);
        assert!(!args.contains(&"--extract-audio"));
        assert!(args.iter().any(|arg| arg.contains("ext=m4a")));
    }

    #[test]
    fn progress_clamps_to_unit_interval() {
        let progress = Fraction::default();
        report_progress("50 100", &progress);
        assert_eq!(progress.get(), Some(0.5));
        report_progress("200 100", &progress);
        assert_eq!(progress.get(), Some(1.0));
    }
}
