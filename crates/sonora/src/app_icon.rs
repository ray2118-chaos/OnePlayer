//! Runtime window and taskbar icon management on Windows, supporting Sonora's embedded icon,
//! built-in brand presets (Spotify, YouTube Music, Apple Music, SoundCloud, Vinyl), and any
//! user-selected PNG/ICO/SVG/JPEG logo file — with live updates and zero restart.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context as _, Result};
use gpui::{App, Global, Subscription};
use state::{AppIconPreset, Sonora};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyIcon, HICON, ICON_BIG, ICON_SMALL, ICONINFO, IMAGE_ICON,
    LR_DEFAULTCOLOR, LoadImageW, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SendMessageW,
    WM_DPICHANGED, WM_NCDESTROY, WM_SETICON, WM_SETTINGCHANGE,
};
use windows::core::PCWSTR;

const SUBCLASS: usize = 0x736f_6963;
/// GPUI and winresource use the first icon group in the executable.
const RESOURCE: PCWSTR = PCWSTR(1 as _);

const SPOTIFY_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="30" fill="#1DB954"/><path d="M18 24.5c9.8-3 20.6-2.5 29.2 1.8" fill="none" stroke="#111111" stroke-width="4.8" stroke-linecap="round"/><path d="M20 33.8c8-2.4 16.8-2 23.8 1.5" fill="none" stroke="#111111" stroke-width="4.2" stroke-linecap="round"/><path d="M22 42.3c6.2-1.8 13.1-1.5 18.6 1.2" fill="none" stroke="#111111" stroke-width="3.6" stroke-linecap="round"/></svg>"##;
const YOUTUBE_MUSIC_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="30" fill="#FF0033"/><circle cx="32" cy="32" r="18" fill="none" stroke="#FFFFFF" stroke-width="3.4"/><polygon points="27,22 45,32 27,42" fill="#FFFFFF"/></svg>"##;
const APPLE_MUSIC_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><defs><linearGradient id="g" x1="0" y1="0" x2="0" y2="1"><stop offset="0%" stop-color="#FA5C7C"/><stop offset="100%" stop-color="#FA233B"/></linearGradient></defs><rect x="2" y="2" width="60" height="60" rx="14" fill="url(#g)"/><path d="M44 16v22.5a6.5 6.5 0 1 1-4-6V23l-14 3.2v16.3a6.5 6.5 0 1 1-4-6V22.5a3 3 0 0 1 2.3-2.9l16.2-3.7A3 3 0 0 1 44 16z" fill="#FFFFFF"/></svg>"##;
const SOUNDCLOUD_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect x="2" y="2" width="60" height="60" rx="14" fill="#FF5500"/><path d="M29 44h19a7 7 0 0 0 0-14h-.6a10 10 0 0 0-18.9-4.5V44z" fill="#FFFFFF"/><rect x="22" y="29" width="3.5" height="15" rx="1.7" fill="#FFFFFF"/><rect x="16" y="33" width="3.5" height="11" rx="1.7" fill="#FFFFFF"/><rect x="10" y="37" width="3.5" height="7" rx="1.7" fill="#FFFFFF"/></svg>"##;
const VINYL_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="30" fill="#18181B" stroke="#3F3F46" stroke-width="2"/><circle cx="32" cy="32" r="23" fill="none" stroke="#27272A" stroke-width="2"/><circle cx="32" cy="32" r="17" fill="none" stroke="#2E2E33" stroke-width="1.5"/><circle cx="32" cy="32" r="11" fill="#38BDF8"/><circle cx="32" cy="32" r="3.4" fill="#18181B"/></svg>"##;

#[derive(Clone, Default, PartialEq, Eq)]
struct Choice {
    preset: AppIconPreset,
    path: Option<PathBuf>,
}

fn current_choice() -> &'static Mutex<Choice> {
    static CHOICE: OnceLock<Mutex<Choice>> = OnceLock::new();
    CHOICE.get_or_init(|| Mutex::new(Choice::default()))
}

struct Installed {
    hwnd: usize,
    last: Choice,
    _watch: Subscription,
}

impl Global for Installed {}

/// Owns the small and large icons for one window until replacement or window destruction.
#[derive(Default)]
struct Icons {
    small: Option<HICON>,
    large: Option<HICON>,
}

impl Icons {
    fn refresh(&mut self, hwnd: HWND, dpi: u32) {
        if let Err(error) = self.replace(hwnd, dpi) {
            log::warn!("icon: cannot set the window icons: {error:#}");
        }
    }

    /// Loads owned handles because shared icon caching ignores the requested size.
    /// Failed loads leave the current pair in place.
    fn replace(&mut self, hwnd: HWND, dpi: u32) -> Result<()> {
        let choice = current_choice()
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let small_w = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) }.max(16);
        let small_h = unsafe { GetSystemMetricsForDpi(SM_CYSMICON, dpi) }.max(16);
        let large_w = unsafe { GetSystemMetricsForDpi(SM_CXICON, dpi) }.max(32);
        let large_h = unsafe { GetSystemMetricsForDpi(SM_CYICON, dpi) }.max(32);

        let mut next = Self::default();
        if let (Some(small_rgba), Some(large_rgba)) = (
            render_rgba(choice.preset, choice.path.as_deref(), small_w as u32),
            render_rgba(choice.preset, choice.path.as_deref(), large_w as u32),
        ) {
            next.small = hicon_from_rgba(&small_rgba, small_w as u32);
            next.large = hicon_from_rgba(&large_rgba, large_w as u32);
        }

        unsafe {
            if next.small.is_none() || next.large.is_none() {
                let module =
                    GetModuleHandleW(None).context("cannot find the executable resources")?;
                let small = LoadImageW(
                    Some(module.into()),
                    RESOURCE,
                    IMAGE_ICON,
                    small_w,
                    small_h,
                    LR_DEFAULTCOLOR,
                )
                .context("cannot load the small icon")?;
                next.small = Some(HICON(small.0));
                let large = LoadImageW(
                    Some(module.into()),
                    RESOURCE,
                    IMAGE_ICON,
                    large_w,
                    large_h,
                    LR_DEFAULTCOLOR,
                )
                .context("cannot load the large icon")?;
                next.large = Some(HICON(large.0));
            }
            if let Some(small) = next.small {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(small.0 as isize)),
                );
            }
            if let Some(large) = next.large {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as usize)),
                    Some(LPARAM(large.0 as isize)),
                );
            }
        }
        *self = next;
        Ok(())
    }
}

impl Drop for Icons {
    fn drop(&mut self) {
        for icon in [self.small.take(), self.large.take()].into_iter().flatten() {
            let _ = unsafe { DestroyIcon(icon) };
        }
    }
}

/// Gives the window separate small and large icons, reloads them on DPI changes, and watches
/// settings for live custom icon updates.
pub fn install(handle: *mut c_void, cx: &mut App) {
    let hwnd = HWND(handle);
    let choice = {
        let settings = Sonora::global(cx).settings.read(cx);
        Choice {
            preset: settings.app_icon(),
            path: settings.app_icon_path(),
        }
    };
    if let Ok(mut slot) = current_choice().lock() {
        *slot = choice.clone();
    }

    let data = Box::into_raw(Box::<Icons>::default());
    unsafe {
        if !SetWindowSubclass(hwnd, Some(subclass), SUBCLASS, data as usize).as_bool() {
            drop(Box::from_raw(data));
            log::warn!("icon: cannot listen for display scale changes");
            return;
        }
        (*data).refresh(hwnd, GetDpiForWindow(hwnd));
    }

    let settings = Sonora::global(cx).settings.clone();
    let watch = cx.observe(&settings, |_, cx| {
        let next = {
            let s = Sonora::global(cx).settings.read(cx);
            Choice {
                preset: s.app_icon(),
                path: s.app_icon_path(),
            }
        };
        let (hwnd_raw, changed) = {
            let state = cx.global_mut::<Installed>();
            if state.last == next {
                (state.hwnd, false)
            } else {
                state.last = next.clone();
                (state.hwnd, true)
            }
        };
        if changed {
            if let Ok(mut slot) = current_choice().lock() {
                *slot = next;
            }
            unsafe {
                let hwnd = HWND(hwnd_raw as *mut c_void);
                SendMessageW(hwnd, WM_SETTINGCHANGE, None, None);
            }
        }
    });
    cx.set_global(Installed {
        hwnd: handle as usize,
        last: choice,
        _watch: watch,
    });
}

/// Renders a custom icon preset (or user image file) to straight `RGBA8` bytes of `size × size`.
/// Returns `None` for `AppIconPreset::Default` so callers fall back to Sonora's embedded icon.
pub fn render_rgba(
    preset: AppIconPreset,
    custom_path: Option<&Path>,
    size: u32,
) -> Option<Vec<u8>> {
    let s = size.max(8);
    let svg = match preset {
        AppIconPreset::Default => return None,
        AppIconPreset::Spotify => Some(SPOTIFY_SVG),
        AppIconPreset::YouTubeMusic => Some(YOUTUBE_MUSIC_SVG),
        AppIconPreset::AppleMusic => Some(APPLE_MUSIC_SVG),
        AppIconPreset::SoundCloud => Some(SOUNDCLOUD_SVG),
        AppIconPreset::Vinyl => Some(VINYL_SVG),
        AppIconPreset::Custom => None,
    };
    if let Some(svg) = svg {
        return rasterize_svg(svg, s);
    }
    let path = custom_path?;
    let bytes = std::fs::read(path).ok()?;
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
    {
        let text = std::str::from_utf8(&bytes).ok()?;
        return rasterize_svg(text, s);
    }
    let img = image::load_from_memory(&bytes)
        .ok()?
        .resize_to_fill(s, s, image::imageops::FilterType::Lanczos3)
        .into_rgba8();
    Some(img.into_raw())
}

fn rasterize_svg(svg: &str, size: u32) -> Option<Vec<u8>> {
    let tree = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default()).ok()?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size)?;
    let sx = size as f32 / tree.size().width().max(1.0);
    let sy = size as f32 / tree.size().height().max(1.0);
    let scale = sx.min(sy);
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    // Un-premultiply for standard straight RGBA8 (works cleanly with tray-icon and BGRA HICON).
    let mut out = pixmap.data().to_vec();
    for px in out.as_chunks_mut::<4>().0 {
        let a = px[3] as u32;
        if a > 0 && a < 255 {
            px[0] = ((px[0] as u32 * 255) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255) / a).min(255) as u8;
        }
    }
    Some(out)
}

fn hicon_from_rgba(rgba: &[u8], size: u32) -> Option<HICON> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let mut bits = std::ptr::null_mut();
        let colour = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (size * size * 4) as usize);
        for (src, out) in rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0)
        {
            out[0] = src[2];
            out[1] = src[1];
            out[2] = src[0];
            out[3] = src[3];
        }
        let mask_bytes = vec![0u8; (size as usize).div_ceil(8) * size as usize];
        let mask = CreateBitmap(
            size as i32,
            size as i32,
            1,
            1,
            Some(mask_bytes.as_ptr() as _),
        );
        let icon_info = ICONINFO {
            fIcon: true.into(),
            hbmMask: mask,
            hbmColor: colour,
            ..Default::default()
        };
        let created = CreateIconIndirect(&icon_info).ok();
        let _ = DeleteObject(HGDIOBJ(colour.0));
        let _ = DeleteObject(HGDIOBJ(mask.0));
        created
    }
}

/// Tracks monitor and system metric changes without taking over GPUI's window procedure.
unsafe extern "system" fn subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass: usize,
    data: usize,
) -> LRESULT {
    unsafe {
        match message {
            WM_DPICHANGED => (*(data as *mut Icons)).refresh(hwnd, (wparam.0 & 0xffff) as u32),
            WM_SETTINGCHANGE => (*(data as *mut Icons)).refresh(hwnd, GetDpiForWindow(hwnd)),
            WM_NCDESTROY => {
                let _ = RemoveWindowSubclass(hwnd, Some(subclass), SUBCLASS);
                let result = DefSubclassProc(hwnd, message, wparam, lparam);
                drop(Box::from_raw(data as *mut Icons));
                return result;
            }
            _ => {}
        }
        DefSubclassProc(hwnd, message, wparam, lparam)
    }
}
