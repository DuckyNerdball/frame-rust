//! Native Windows system tray icon (`Shell_NotifyIconW`) with RAII cleanup,
//! left-click and right-click activation, and a matte-dark custom owner-drawn
//! Win32 popup menu. With the UI it shows a preview of the wallpaper on screen, a row of
//! playback buttons (previous, play/pause, next, mute), `Open frame-rust`, the recent
//! wallpapers, `Reload` and `Exit`; workers keep the plain `Pause`/`Mute`/`Reload`/`Exit` menu.
//! The preview picture is decoded only while the menu is open.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{
    COLORREF, GENERIC_READ, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, AlphaBlend, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS,
    DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW,
    ExcludeClipRect, FillRect, GetStockObject, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN, LineTo,
    MONITOR_DEFAULTTONEAREST, MonitorFromPoint, MoveToEx, NULL_PEN, OUT_TT_PRECIS, PS_SOLID,
    RoundRect, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, IWICPalette,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODA_DRAWENTIRE, ODS_SELECTED,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMenuItemRect,
    GetMessagePos, GetWindowLongPtrW, HICON, HMENU, IDI_APPLICATION, LR_DEFAULTCOLOR, LoadIconW,
    MENUINFO, MF_DISABLED, MF_ENABLED, MF_GRAYED, MF_OWNERDRAW, MF_POPUP, MIM_BACKGROUND,
    MIM_STYLE, MNS_NOCHECK, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, PM_REMOVE, PeekMessageW,
    PostMessageW, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetMenuInfo,
    SetWindowLongPtrW, TPM_LEFTBUTTON, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_DISPLAYCHANGE, WM_DRAWITEM,
    WM_ENDSESSION, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_MEASUREITEM, WM_MENUSELECT, WM_NULL,
    WM_POWERBROADCAST, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::PCWSTR;

use crate::error::{Result, last_win32_err, win32_err};
use crate::raii::{OwnedHwnd, WindowClassGuard};
use crate::tray_layout::{self, Rect};
pub use crate::{MAX_RECENTS, TrayCommand, TrayLabels, TrayMenuState};

const WM_TRAY_CALLBACK: u32 = WM_APP + 42;
const TRAY_ICON_UID: u32 = 1;

const CMD_OPEN_UI: usize = 1000;
const CMD_TOGGLE_PAUSE: usize = 1001;
const CMD_TOGGLE_MUTE: usize = 1002;
const CMD_RELOAD: usize = 1003;
const CMD_EXIT: usize = 1004;
const CMD_NEXT_WALLPAPER: usize = 1005;
const CMD_NEXT_PLAYLIST: usize = 1006;
/// The playback button row; which button was hit comes from the click position.
const CMD_BUTTON_ROW: usize = 1007;
/// Recent wallpaper `i` is `CMD_RECENT_BASE + i`, `i < MAX_RECENTS`.
const CMD_RECENT_BASE: usize = 1100;

/// Buttons of the playback row, left to right.
const ROW_BUTTONS: usize = 4;
/// Menu width at 96 DPI: plain worker menu and the UI menu with preview and buttons.
const MENU_WIDTH_PLAIN: i32 = 184;
const MENU_WIDTH_RICH: i32 = 240;
/// Preview layout at 96 DPI: side and top padding, 16:9 picture box, title line.
const PREVIEW_PAD: i32 = 12;
const PREVIEW_TITLE_H: i32 = 28;
const BUTTON_ROW_H: i32 = 40;
/// Largest preview picture decoded for the menu (64 megapixels).
const MAX_PREVIEW_PIXELS: u64 = 64 * 1024 * 1024;
/// "Segoe MDL2 Assets" glyphs (Windows 10 and 11).
const GLYPH_PREVIOUS: u16 = 0xE892;
const GLYPH_PLAY: u16 = 0xE768;
const GLYPH_PAUSE: u16 = 0xE769;
const GLYPH_NEXT: u16 = 0xE893;
const GLYPH_VOLUME: u16 = 0xE767;
const GLYPH_MUTE: u16 = 0xE74F;
const GLYPH_CHEVRON_RIGHT: u16 = 0xE76C;

// Native Windows 11 dark context menu palette (Win32 COLORREF is 0x00BBGGRR).
const COLOR_MENU_BG: COLORREF = COLORREF(0x002B_2B2B); // #2b2b2b
const COLOR_MENU_HOVER: COLORREF = COLORREF(0x0038_3838); // #383838
const COLOR_MENU_SEP: COLORREF = COLORREF(0x003E_3E3E); // #3e3e3e
const COLOR_MENU_TEXT: COLORREF = COLORREF(0x00F3_F3F3); // #f3f3f3
const COLOR_MENU_CHECK: COLORREF = COLORREF(0x00E0_E0E0); // #e0e0e0
const COLOR_MENU_DIM: COLORREF = COLORREF(0x0080_8080); // #808080

static NEXT_TRAY_CLASS_ID: AtomicUsize = AtomicUsize::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    /// A text row with a command.
    Text,
    Separator,
    /// Picture and title of the wallpaper on screen; not selectable.
    Preview,
    /// The playback button row ([`CMD_BUTTON_ROW`]).
    Buttons,
    /// The "Recent Wallpapers" row opening the submenu of [`ItemKind::Recent`] rows.
    Submenu,
    /// A recent wallpaper, inside the submenu.
    Recent,
}

#[derive(Debug, Clone)]
struct TrayMenuItem {
    id: usize,
    kind: ItemKind,
    is_primary: bool,
    checked: bool,
    label: Vec<u16>,
}

impl TrayMenuItem {
    fn new(id: usize, kind: ItemKind, label: &str) -> Self {
        Self {
            id,
            kind,
            is_primary: false,
            checked: false,
            label: if label.is_empty() {
                Vec::new()
            } else {
                encode_wide(label)
            },
        }
    }

    fn separator() -> Self {
        Self::new(0, ItemKind::Separator, "")
    }
}

/// The preview picture, decoded for one opening of the menu.
struct PreviewBitmap {
    bitmap: OwnedBitmap,
    width: i32,
    height: i32,
}

struct ActiveMenuRenderState {
    items: Vec<TrayMenuItem>,
    dpi: u32,
    width: i32,
    paused: bool,
    muted: bool,
    has_previous: bool,
    preview: Option<PreviewBitmap>,
    /// Position of the button row in the top-level menu, for `GetMenuItemRect`.
    button_row_pos: Option<u32>,
    /// Screen rectangle of the button row, noted while the menu window exists.
    button_row_rect: Cell<Option<RECT>>,
    font_regular: OwnedFont,
    font_bold: OwnedFont,
    font_icons: OwnedFont,
    font_chevron: OwnedFont,
    brush_bg: OwnedBrush,
    brush_hover: OwnedBrush,
    brush_sep: OwnedBrush,
    pen_check: OwnedPen,
}

impl ActiveMenuRenderState {
    /// Notes the button row's screen rectangle; `hmenu` is the top-level menu.
    fn note_button_row_rect(&self, hmenu: HMENU) {
        let Some(pos) = self.button_row_pos else {
            return;
        };
        let mut rc = RECT::default();
        // SAFETY: `hmenu` is the live popup menu `TrackPopupMenu` is showing; with no window
        // given, Windows finds the menu window itself. `rc` is a valid out pointer.
        if unsafe { GetMenuItemRect(None, hmenu, pos, &mut rc) }.is_ok() {
            self.button_row_rect.set(Some(rc));
        }
    }
}

struct TraySharedState {
    has_ui: bool,
    paused: bool,
    muted: bool,
    has_playlists: bool,
    labels: TrayLabels,
    menu: TrayMenuState,
    tooltip: String,
    taskbar_created_msg: u32,
    needs_readd: bool,
    display_changed: bool,
    queue: VecDeque<TrayCommand>,
    active_menu: Option<ActiveMenuRenderState>,
}

/// RAII wrapper around a Win32 `HMENU` ensuring `DestroyMenu` runs on drop.
struct OwnedMenu(HMENU);

impl Drop for OwnedMenu {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` was created by `CreatePopupMenu` and owned exclusively by `OwnedMenu`.
            unsafe {
                let _ = DestroyMenu(self.0);
            }
        }
    }
}

/// RAII wrapper around a custom Win32 `HICON` ensuring `DestroyIcon` runs on drop.
struct OwnedIcon(HICON);

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` was created via `CreateIconFromResourceEx` and owned exclusively here.
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

/// RAII wrapper around a GDI `HBRUSH`.
struct OwnedBrush(HBRUSH);

impl OwnedBrush {
    fn solid(color: COLORREF) -> Self {
        // SAFETY: `CreateSolidBrush` allocates an owned GDI solid brush handle.
        Self(unsafe { CreateSolidBrush(color) })
    }
}

impl Drop for OwnedBrush {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned GDI brush not selected into any active DC.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

/// RAII wrapper around a GDI `HPEN`.
struct OwnedPen(HPEN);

impl OwnedPen {
    fn solid(width: i32, color: COLORREF) -> Self {
        // SAFETY: `CreatePen` allocates an owned GDI pen handle.
        Self(unsafe { CreatePen(PS_SOLID, width, color) })
    }
}

impl Drop for OwnedPen {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned GDI pen not selected into any active DC.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

/// RAII wrapper around a GDI `HFONT`.
struct OwnedFont(HFONT);

impl OwnedFont {
    fn segoe_ui(px_height: i32, weight: i32) -> Self {
        Self::with_face("Segoe UI", px_height, weight)
    }

    fn with_face(face: &str, px_height: i32, weight: i32) -> Self {
        let face = encode_wide(face);
        // SAFETY: `CreateFontW` creates an owned GDI font handle from a NUL-terminated UTF-16 face name.
        let hfont = unsafe {
            CreateFontW(
                -px_height,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_TT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                PCWSTR::from_raw(face.as_ptr()),
            )
        };
        Self(hfont)
    }
}

impl Drop for OwnedFont {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned GDI font not selected into any active DC.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

/// RAII wrapper around a GDI `HBITMAP` (a DIB section).
struct OwnedBitmap(HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned bitmap, selected into a memory DC only for
            // the length of one `AlphaBlend` call.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

/// RAII wrapper around a memory DC from `CreateCompatibleDC`.
struct OwnedMemoryDc(HDC);

impl Drop for OwnedMemoryDc {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` came from `CreateCompatibleDC` and is owned here; the caller put
            // back its original bitmap before the drop.
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

/// COM for the current thread while the preview is decoded. A thread that already has COM
/// (the UI thread, for WebView2) just keeps it.
struct ComScope {
    initialized: bool,
}

impl ComScope {
    fn enter() -> Self {
        // SAFETY: `CoInitializeEx` may be called on any thread; `S_FALSE` (already initialized)
        // also counts and is paired with `CoUninitialize`; `RPC_E_CHANGED_MODE` is not.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self {
            initialized: hr.is_ok(),
        }
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: Paired with a successful `CoInitializeEx` on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Native Windows taskbar notification-area icon with automatic `NIM_DELETE` teardown.
pub struct SystemTrayIcon {
    // Field order: remove tray icon before destroying HWND, custom icon, and unregistering class.
    hwnd: OwnedHwnd,
    custom_icon: Option<OwnedIcon>,
    _class_guard: WindowClassGuard,
    state: Box<RefCell<TraySharedState>>,
    icon_added: bool,
}

impl SystemTrayIcon {
    /// Creates a hidden `HWND_MESSAGE` owner window and registers the tray icon with `tooltip`.
    pub fn new(tooltip: &str) -> Result<Self> {
        Self::new_internal(tooltip, false, None, TrayLabels::default())
    }

    /// Creates a tray icon configured for the desktop GUI app: a left click opens the UI window,
    /// a right click the menu.
    pub fn new_with_ui(tooltip: &str) -> Result<Self> {
        Self::new_internal(tooltip, true, None, TrayLabels::default())
    }

    /// Creates a UI-mode tray icon rendered from custom PNG bytes (`tray.png`) when provided.
    pub fn new_with_ui_and_icon(tooltip: &str, custom_icon_png: Option<&[u8]>) -> Result<Self> {
        Self::new_internal(tooltip, true, custom_icon_png, TrayLabels::default())
    }

    /// Creates a UI-mode tray icon with caller-supplied localized menu labels.
    pub fn new_with_ui_and_icon_and_labels(
        tooltip: &str,
        custom_icon_png: Option<&[u8]>,
        labels: TrayLabels,
    ) -> Result<Self> {
        Self::new_internal(tooltip, true, custom_icon_png, labels)
    }

    fn new_internal(
        tooltip: &str,
        has_ui: bool,
        custom_icon_png: Option<&[u8]>,
        labels: TrayLabels,
    ) -> Result<Self> {
        // SAFETY: `GetModuleHandleW(None)` returns the calling executable's `HMODULE`.
        let hmodule = unsafe { GetModuleHandleW(None) }
            .map_err(|e| win32_err("GetModuleHandleW(tray)", e))?;
        let hinstance = HINSTANCE(hmodule.0);

        let class_id = NEXT_TRAY_CLASS_ID.fetch_add(1, Ordering::Relaxed);
        let class_name_wide = encode_wide(&format!("FrameRustTrayMsgWin_{class_id}"));

        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR::from_raw(class_name_wide.as_ptr()),
            ..Default::default()
        };
        // SAFETY: `wc` holds a valid `tray_wnd_proc` and NUL-terminated UTF-16 `class_name_wide`.
        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            return Err(last_win32_err("RegisterClassW(tray)"));
        }
        // SAFETY: `class_name_wide` was just registered against `hinstance`.
        let class_guard = unsafe { WindowClassGuard::new(class_name_wide, hinstance) };

        let taskbar_created_wide = encode_wide("TaskbarCreated");
        // SAFETY: `taskbar_created_wide` is NUL-terminated UTF-16.
        let taskbar_created_msg =
            unsafe { RegisterWindowMessageW(PCWSTR::from_raw(taskbar_created_wide.as_ptr())) };

        let state = Box::new(RefCell::new(TraySharedState {
            has_ui,
            paused: false,
            muted: false,
            has_playlists: false,
            labels,
            menu: TrayMenuState::default(),
            tooltip: tooltip.to_string(),
            taskbar_created_msg,
            needs_readd: false,
            display_changed: false,
            queue: VecDeque::new(),
            active_menu: None,
        }));

        // Use a hidden top-level `WS_OVERLAPPED` window (never shown, 0x0) rather than
        // `HWND_MESSAGE` so Windows delivers the `TaskbarCreated` broadcast when Explorer starts
        // after logon or restarts, allowing the tray icon to auto-register reliably.
        // SAFETY: Creating a hidden top-level window using our registered class.
        let raw_hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_guard.as_pcwstr(),
                PCWSTR::null(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .map_err(|e| win32_err("CreateWindowExW(tray)", e))?;
        // SAFETY: `raw_hwnd` was just created on this thread and is owned by `OwnedHwnd`.
        let hwnd = unsafe { OwnedHwnd::from_raw(raw_hwnd) };

        let state_ptr = (&*state) as *const RefCell<TraySharedState> as isize;
        // SAFETY: `state` is heap-boxed and remains at a stable address for the lifetime of `Self`,
        // and `Drop` removes the tray icon and destroys `hwnd` before `state` is dropped.
        unsafe {
            let _ = SetWindowLongPtrW(hwnd.raw(), GWLP_USERDATA, state_ptr);
        }

        let custom_icon = custom_icon_png.and_then(|png| {
            // SAFETY: Windows Vista+ natively decodes PNG buffers passed to `CreateIconFromResourceEx`.
            unsafe { CreateIconFromResourceEx(png, true, 0x0003_0000, 32, 32, LR_DEFAULTCOLOR) }
                .ok()
                .map(OwnedIcon)
        });
        let icon_override = custom_icon.as_ref().map(|i| i.0);

        let nid = build_notify_icon_data(hwnd.raw(), tooltip, icon_override)?;
        // SAFETY: `nid` has `cbSize == size_of::<NOTIFYICONDATAW>()` and valid `hWnd`.
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() };
        if !added {
            // Early Windows logon can run before `Shell_TrayWnd` is ready; keep the tray owner
            // alive and let `TaskbarCreated` / `poll_commands()` retry `NIM_ADD` cleanly.
            tracing::warn!("Shell_NotifyIconW(NIM_ADD) deferred; will retry when taskbar is ready");
        }

        Ok(Self {
            hwnd,
            custom_icon,
            _class_guard: class_guard,
            state,
            icon_added: added,
        })
    }

    /// Replaces the native menu labels (e.g. after switching UI language).
    pub fn set_labels(&mut self, labels: TrayLabels) {
        self.state.borrow_mut().labels = labels;
    }

    /// Whether the menu offers "Next Playlist".
    pub fn set_has_playlists(&self, has_playlists: bool) {
        self.state.borrow_mut().has_playlists = has_playlists;
    }

    /// Replaces the preview, title and recent wallpapers the UI menu shows. Cheap: nothing is
    /// decoded until the menu opens.
    pub fn set_menu_state(&self, mut menu: TrayMenuState) {
        menu.recents.truncate(MAX_RECENTS);
        self.state.borrow_mut().menu = menu;
    }

    /// Shows a Windows notification from the tray icon. Clicking it opens the window.
    pub fn notify(&self, title: &str, body: &str) {
        if !self.icon_added {
            return;
        }
        let icon_override = self.custom_icon.as_ref().map(|i| i.0);
        let tooltip = self.state.borrow().tooltip.clone();
        let Ok(mut nid) = build_notify_icon_data(self.hwnd.raw(), &tooltip, icon_override) else {
            return;
        };
        nid.uFlags |= NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO;
        copy_wide(title, &mut nid.szInfoTitle);
        copy_wide(body, &mut nid.szInfo);
        // SAFETY: `nid` is properly sized and references our live tray icon.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    /// Updates menu checkmarks (`paused`, `muted`) and refreshes the tray tooltip text.
    pub fn update_status(&mut self, paused: bool, muted: bool, tooltip: &str) {
        {
            let mut st = self.state.borrow_mut();
            st.paused = paused;
            st.muted = muted;
            st.tooltip.clear();
            st.tooltip.push_str(tooltip);
        }
        let icon_override = self.custom_icon.as_ref().map(|i| i.0);
        if let Ok(nid) = build_notify_icon_data(self.hwnd.raw(), tooltip, icon_override) {
            if self.icon_added {
                // SAFETY: `nid` is properly sized and references our live tray icon.
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                }
            } else {
                // SAFETY: `nid` is properly sized; retry `NIM_ADD` once taskbar is available.
                self.icon_added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() };
            }
        }
    }

    /// Returns whether the desktop layout changed since the last call.
    pub fn take_display_change(&mut self) -> bool {
        std::mem::take(&mut self.state.borrow_mut().display_changed)
    }

    /// Pumps pending Win32 messages for the tray window (non-blocking) and drains queued commands.
    pub fn poll_commands(&mut self) -> Vec<TrayCommand> {
        let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
        // SAFETY: `PeekMessageW` scoped to `self.hwnd.raw()` pumps only tray window messages.
        unsafe {
            while PeekMessageW(&mut msg, Some(self.hwnd.raw()), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let (needs_readd, tooltip) = {
            let mut st = self.state.borrow_mut();
            let flag = std::mem::take(&mut st.needs_readd);
            (flag || !self.icon_added, st.tooltip.clone())
        };
        if needs_readd {
            let icon_override = self.custom_icon.as_ref().map(|i| i.0);
            if let Ok(nid) = build_notify_icon_data(self.hwnd.raw(), &tooltip, icon_override) {
                // SAFETY: `nid` is properly sized and re-registers the icon after early boot or Explorer restart.
                self.icon_added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() };
            }
        }
        let mut st = self.state.borrow_mut();
        st.queue.drain(..).collect()
    }
}

impl Drop for SystemTrayIcon {
    fn drop(&mut self) {
        if self.icon_added {
            let nid = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd.raw(),
                uID: TRAY_ICON_UID,
                ..Default::default()
            };
            // SAFETY: `NIM_DELETE` cleanly removes the notification icon from the taskbar.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.icon_added = false;
        }
        // Clear GWLP_USERDATA before `OwnedHwnd` destroys the window so `tray_wnd_proc`
        // cannot dereference `state` during teardown.
        // SAFETY: `self.hwnd` is still valid until field drop runs after this `Drop::drop`.
        unsafe {
            let _ = SetWindowLongPtrW(self.hwnd.raw(), GWLP_USERDATA, 0);
        }
    }
}

fn build_notify_icon_data(
    hwnd: HWND,
    tooltip: &str,
    custom_icon: Option<HICON>,
) -> Result<NOTIFYICONDATAW> {
    let icon = match custom_icon {
        Some(h) => h,
        None => {
            // SAFETY: `LoadIconW(None, IDI_APPLICATION)` loads the standard system application icon.
            unsafe { LoadIconW(None, IDI_APPLICATION) }
                .map_err(|e| win32_err("LoadIconW(IDI_APPLICATION)", e))?
        }
    };
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_UID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: icon,
        ..Default::default()
    };
    copy_wide(tooltip, &mut nid.szTip);
    Ok(nid)
}

/// Copies `text` into a fixed wide-string field, cut short if need be and always terminated.
fn copy_wide(text: &str, field: &mut [u16]) {
    let mut len = 0;
    for (slot, unit) in field.iter_mut().zip(text.encode_utf16()) {
        *slot = unit;
        len += 1;
    }
    let end = len.min(field.len().saturating_sub(1));
    if let Some(slot) = field.get_mut(end) {
        *slot = 0;
    }
}

fn scale_px(px_at_96: i32, dpi: u32) -> i32 {
    ((px_at_96 as i64 * dpi.max(96) as i64 + 48) / 96) as i32
}

fn dpi_at_point(pt: POINT) -> u32 {
    // SAFETY: `MonitorFromPoint` and `GetDpiForMonitor` safely query effective DPI for `pt`.
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() && dpi_x >= 96
        {
            return dpi_x;
        }
    }
    96
}

/// The menu rows. With the UI: preview (when a wallpaper is on screen), playback buttons,
/// `Open frame-rust`, `Next Playlist`, the recents submenu (when there are recents), `Reload`
/// and `Exit`. Workers: `Pause`/`Resume`, `Mute`/`Unmute`, `Reload`, `Exit`.
fn build_menu_items(
    has_ui: bool,
    paused: bool,
    muted: bool,
    has_playlists: bool,
    labels: &TrayLabels,
    menu: &TrayMenuState,
) -> Vec<TrayMenuItem> {
    let mut items = Vec::with_capacity(12 + menu.recents.len());
    if has_ui {
        if let Some(title) = &menu.title {
            items.push(TrayMenuItem::new(0, ItemKind::Preview, title));
        }
        items.push(TrayMenuItem::new(CMD_BUTTON_ROW, ItemKind::Buttons, ""));
        items.push(TrayMenuItem::separator());
        let mut open = TrayMenuItem::new(CMD_OPEN_UI, ItemKind::Text, &labels.open_ui);
        open.is_primary = true;
        items.push(open);
        items.push(TrayMenuItem::separator());
        if has_playlists {
            items.push(TrayMenuItem::new(
                CMD_NEXT_PLAYLIST,
                ItemKind::Text,
                &labels.next_playlist,
            ));
        }
        if !menu.recents.is_empty() {
            items.push(TrayMenuItem::new(0, ItemKind::Submenu, &labels.recents));
            for (i, title) in menu.recents.iter().take(MAX_RECENTS).enumerate() {
                items.push(TrayMenuItem::new(
                    CMD_RECENT_BASE + i,
                    ItemKind::Recent,
                    title,
                ));
            }
        }
    } else {
        let mut pause = TrayMenuItem::new(
            CMD_TOGGLE_PAUSE,
            ItemKind::Text,
            if paused {
                &labels.resume
            } else {
                &labels.pause
            },
        );
        pause.checked = paused;
        items.push(pause);
        let mut mute = TrayMenuItem::new(
            CMD_TOGGLE_MUTE,
            ItemKind::Text,
            if muted { &labels.unmute } else { &labels.mute },
        );
        mute.checked = muted;
        items.push(mute);
    }
    items.push(TrayMenuItem::new(
        CMD_RELOAD,
        ItemKind::Text,
        &labels.reload,
    ));
    items.push(TrayMenuItem::separator());
    items.push(TrayMenuItem::new(CMD_EXIT, ItemKind::Text, &labels.exit));
    items
}

/// The command for a button of the playback row.
fn row_button_command(index: usize, has_previous: bool) -> Option<TrayCommand> {
    match index {
        0 if has_previous => Some(TrayCommand::PreviousWallpaper),
        1 => Some(TrayCommand::TogglePause),
        2 => Some(TrayCommand::NextWallpaper),
        3 => Some(TrayCommand::ToggleMute),
        _ => None,
    }
}

/// Maps the id `TrackPopupMenu` returned to a command (the button row is handled apart).
fn command_for_id(id: usize) -> Option<TrayCommand> {
    match id {
        CMD_OPEN_UI => Some(TrayCommand::OpenUi),
        CMD_NEXT_WALLPAPER => Some(TrayCommand::NextWallpaper),
        CMD_NEXT_PLAYLIST => Some(TrayCommand::NextPlaylist),
        CMD_TOGGLE_PAUSE => Some(TrayCommand::TogglePause),
        CMD_TOGGLE_MUTE => Some(TrayCommand::ToggleMute),
        CMD_RELOAD => Some(TrayCommand::Reload),
        CMD_EXIT => Some(TrayCommand::Exit),
        id if (CMD_RECENT_BASE..CMD_RECENT_BASE + MAX_RECENTS).contains(&id) => {
            u8::try_from(id - CMD_RECENT_BASE)
                .ok()
                .map(TrayCommand::OpenRecent)
        }
        _ => None,
    }
}

/// Records sleep, resume and session-end messages, so a log shows what happened to the process
/// around the time it disappeared. Logging only: every message keeps its default handling.
fn log_system_event(msg: u32, wparam: WPARAM, lparam: LPARAM) {
    match msg {
        WM_POWERBROADCAST if wparam.0 == PBT_APMSUSPEND as usize => {
            tracing::info!("Windows is going to sleep");
        }
        WM_POWERBROADCAST if wparam.0 == PBT_APMRESUMEAUTOMATIC as usize => {
            tracing::info!("Windows resumed from sleep");
        }
        // `wparam` is zero when the session end was cancelled.
        WM_ENDSESSION if wparam.0 != 0 => {
            tracing::info!(
                reason = format_args!("{:#x}", lparam.0),
                "Windows asked the app to close (sign-out, shutdown or an installer)"
            );
        }
        _ => {}
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `GWLP_USERDATA` points to `Box<RefCell<TraySharedState>>` while `SystemTrayIcon` is alive.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<TraySharedState>;
    log_system_event(msg, wparam, lparam);
    if !ptr.is_null() {
        // SAFETY: Pointer is non-null and cleared in `SystemTrayIcon::drop` before deallocation.
        let state_cell = unsafe { &*ptr };

        if msg == WM_DISPLAYCHANGE
            && let Ok(mut st) = state_cell.try_borrow_mut()
        {
            st.display_changed = true;
            return LRESULT(0);
        }

        if msg == WM_MEASUREITEM {
            let mis_ptr = lparam.0 as *mut MEASUREITEMSTRUCT;
            if !mis_ptr.is_null()
                && let Ok(st) = state_cell.try_borrow()
                && let Some(ref active) = st.active_menu
            {
                // SAFETY: `lparam` is a valid `MEASUREITEMSTRUCT` pointer supplied by Windows during `TrackPopupMenu`.
                let mis = unsafe { &mut *mis_ptr };
                if let Some(item) = active.items.get(mis.itemData) {
                    let dpi = active.dpi;
                    mis.itemWidth = scale_px(active.width, dpi) as u32;
                    mis.itemHeight = match item.kind {
                        ItemKind::Separator => scale_px(8, dpi),
                        ItemKind::Preview => {
                            let picture = active
                                .preview
                                .as_ref()
                                .map_or(0, |_| preview_box_height(active.width, dpi));
                            scale_px(PREVIEW_PAD, dpi) + picture + scale_px(PREVIEW_TITLE_H, dpi)
                        }
                        ItemKind::Buttons => scale_px(BUTTON_ROW_H, dpi),
                        ItemKind::Text | ItemKind::Submenu | ItemKind::Recent => scale_px(28, dpi),
                    } as u32;
                    return LRESULT(1);
                }
            }
        }

        // The button row's screen rectangle can only be read while the menu window exists.
        if msg == WM_MENUSELECT
            && (wparam.0 & 0xFFFF) == CMD_BUTTON_ROW
            && lparam.0 != 0
            && let Ok(st) = state_cell.try_borrow()
            && let Some(ref active) = st.active_menu
        {
            active.note_button_row_rect(HMENU(lparam.0 as *mut c_void));
        }

        if msg == WM_DRAWITEM {
            let dis_ptr = lparam.0 as *const DRAWITEMSTRUCT;
            if !dis_ptr.is_null()
                && let Ok(st) = state_cell.try_borrow()
                && let Some(ref active) = st.active_menu
            {
                // SAFETY: `lparam` is a valid `DRAWITEMSTRUCT` pointer supplied by Windows during `TrackPopupMenu`.
                let dis = unsafe { &*dis_ptr };
                if dis.itemAction.0 != 0 || dis.itemAction == ODA_DRAWENTIRE {
                    draw_dark_menu_item(dis, active);
                    return LRESULT(1);
                }
            }
        }

        if let Ok(mut st) = state_cell.try_borrow_mut()
            && st.taskbar_created_msg != 0
            && msg == st.taskbar_created_msg
        {
            st.needs_readd = true;
            return LRESULT(0);
        }

        if msg == WM_TRAY_CALLBACK {
            let event = (lparam.0 as u32) & 0xFFFF;
            let has_ui = state_cell.borrow().has_ui;
            // With a window to open, a left click opens it and the menu stays on the right
            // button (#93). A double click arrives as two releases; one request is enough.
            if has_ui && (event == WM_LBUTTONUP || event == NIN_BALLOONUSERCLICK) {
                let mut st = state_cell.borrow_mut();
                if st.queue.back() != Some(&TrayCommand::OpenUi) {
                    st.queue.push_back(TrayCommand::OpenUi);
                }
                return LRESULT(0);
            }
            if event == WM_LBUTTONDBLCLK {
                if !has_ui {
                    state_cell
                        .borrow_mut()
                        .queue
                        .push_back(TrayCommand::TogglePause);
                }
                return LRESULT(0);
            }
            // Workers have no window: both buttons open their menu.
            if event == WM_RBUTTONUP || event == WM_LBUTTONUP {
                let cmd = show_dark_tray_menu(hwnd, state_cell);
                if let Some(cmd) = cmd {
                    state_cell.borrow_mut().queue.push_back(cmd);
                }
                return LRESULT(0);
            }
        }
    }
    // SAFETY: Standard Win32 fallback window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn draw_dark_menu_item(dis: &DRAWITEMSTRUCT, active: &ActiveMenuRenderState) {
    let Some(item) = active.items.get(dis.itemData) else {
        return;
    };
    let hdc = dis.hDC;
    let rc = dis.rcItem;
    let dpi = active.dpi;

    // SAFETY: `hdc` is a valid GDI device context provided by Windows for `WM_DRAWITEM`;
    // every brush, pen, and font handle in `active` outlives `TrackPopupMenu` and every
    // `SelectObject` call restores the previous GDI object before returning.
    unsafe {
        FillRect(hdc, &rc, active.brush_bg.0);

        match item.kind {
            ItemKind::Preview => {
                draw_preview(hdc, rc, item, active);
                return;
            }
            ItemKind::Buttons => {
                // For menus `hwndItem` holds the `HMENU` the item belongs to.
                active.note_button_row_rect(HMENU(dis.hwndItem.0));
                draw_button_row(hdc, rc, active);
                return;
            }
            _ => {}
        }

        if item.kind == ItemKind::Separator {
            let mid_y = (rc.top + rc.bottom) / 2;
            let sep_rc = RECT {
                left: rc.left + scale_px(8, dpi),
                top: mid_y,
                right: rc.right - scale_px(8, dpi),
                bottom: mid_y + 1,
            };
            FillRect(hdc, &sep_rc, active.brush_sep.0);
            return;
        }

        let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;
        if selected {
            let pad_x = scale_px(4, dpi);
            let pad_y = scale_px(1, dpi);
            let radius = scale_px(4, dpi);
            let old_brush = SelectObject(hdc, HGDIOBJ(active.brush_hover.0.0));
            let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
            let _ = RoundRect(
                hdc,
                rc.left + pad_x,
                rc.top + pad_y,
                rc.right - pad_x + 1,
                rc.bottom - pad_y + 1,
                radius,
                radius,
            );
            let _ = SelectObject(hdc, old_pen);
            let _ = SelectObject(hdc, old_brush);
        }

        // Standard minimal monochrome checkmark for active toggle items.
        if item.checked {
            let cx = rc.left + scale_px(11, dpi);
            let cy = (rc.top + rc.bottom) / 2;
            let old_pen = SelectObject(hdc, HGDIOBJ(active.pen_check.0.0));
            let _ = MoveToEx(hdc, cx, cy, None);
            let _ = LineTo(hdc, cx + scale_px(3, dpi), cy + scale_px(3, dpi));
            let _ = LineTo(hdc, cx + scale_px(8, dpi), cy - scale_px(3, dpi));
            let _ = SelectObject(hdc, old_pen);
        }

        let font = if item.is_primary {
            active.font_bold.0
        } else {
            active.font_regular.0
        };
        let old_font = SelectObject(hdc, HGDIOBJ(font.0));
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLOR_MENU_TEXT);

        let mut text_rc = RECT {
            left: rc.left + scale_px(26, dpi),
            top: rc.top,
            right: rc.right - scale_px(10, dpi),
            bottom: rc.bottom,
        };
        let mut text_buf = item.label.clone();
        if text_buf.last() == Some(&0) {
            text_buf.pop();
        }
        let _ = DrawTextW(
            hdc,
            &mut text_buf,
            &mut text_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        let _ = SelectObject(hdc, old_font);

        if item.kind == ItemKind::Submenu {
            let old_font = SelectObject(hdc, HGDIOBJ(active.font_chevron.0.0));
            let mut chevron = [GLYPH_CHEVRON_RIGHT];
            let mut chevron_rc = RECT {
                left: rc.right - scale_px(28, dpi),
                top: rc.top,
                right: rc.right - scale_px(10, dpi),
                bottom: rc.bottom,
            };
            let _ = DrawTextW(
                hdc,
                &mut chevron,
                &mut chevron_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            let _ = SelectObject(hdc, old_font);
            // Keep Windows from painting its own (light) submenu arrow over the dark row.
            let _ = ExcludeClipRect(hdc, rc.left, rc.top, rc.right, rc.bottom);
        }
    }
}

/// Height of the 16:9 picture box of the preview for a menu `width` (at 96 DPI) at `dpi`.
fn preview_box_height(width: i32, dpi: u32) -> i32 {
    scale_px((width - 2 * PREVIEW_PAD) * 9 / 16, dpi)
}

/// The picture box of the preview row `rc`.
fn preview_box(rc: RECT, width: i32, dpi: u32) -> Rect {
    let top = rc.top + scale_px(PREVIEW_PAD, dpi);
    Rect {
        left: rc.left + scale_px(PREVIEW_PAD, dpi),
        top,
        right: rc.right - scale_px(PREVIEW_PAD, dpi),
        bottom: top + preview_box_height(width, dpi),
    }
}

/// Draws the preview picture (if decoded) and the wallpaper title under it.
fn draw_preview(hdc: HDC, rc: RECT, item: &TrayMenuItem, active: &ActiveMenuRenderState) {
    let dpi = active.dpi;
    let mut title_top = rc.top + scale_px(PREVIEW_PAD, dpi);
    if let Some(preview) = &active.preview {
        let area = preview_box(rc, active.width, dpi);
        title_top = area.bottom;
        if let Some(dest) = tray_layout::fit_centered(
            area,
            preview.width.unsigned_abs(),
            preview.height.unsigned_abs(),
        ) {
            blit_premultiplied(hdc, dest, preview);
        }
    }
    // SAFETY: `hdc` is the menu DC of the current `WM_DRAWITEM`; the font outlives the call and
    // is deselected before returning.
    unsafe {
        let old_font = SelectObject(hdc, HGDIOBJ(active.font_bold.0.0));
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLOR_MENU_TEXT);
        let mut text_rc = RECT {
            left: rc.left + scale_px(PREVIEW_PAD, dpi),
            top: title_top,
            right: rc.right - scale_px(PREVIEW_PAD, dpi),
            bottom: rc.bottom,
        };
        let mut text = item.label.clone();
        if text.last() == Some(&0) {
            text.pop();
        }
        let _ = DrawTextW(
            hdc,
            &mut text,
            &mut text_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        let _ = SelectObject(hdc, old_font);
    }
}

/// Copies the premultiplied BGRA preview to `dest` on `hdc`, alpha kept.
fn blit_premultiplied(hdc: HDC, dest: Rect, preview: &PreviewBitmap) {
    // SAFETY: the memory DC is owned by `OwnedMemoryDc`; the preview bitmap is selected into it
    // only for the `AlphaBlend` call and the original bitmap is put back before the DC is freed.
    unsafe {
        let mem = OwnedMemoryDc(CreateCompatibleDC(Some(hdc)));
        if mem.0.0.is_null() {
            return;
        }
        let old = SelectObject(mem.0, HGDIOBJ(preview.bitmap.0.0));
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = AlphaBlend(
            hdc,
            dest.left,
            dest.top,
            dest.width(),
            dest.height(),
            mem.0,
            0,
            0,
            preview.width,
            preview.height,
            blend,
        );
        let _ = SelectObject(mem.0, old);
    }
}

/// Draws the previous, play/pause, next and mute glyphs, one per equal slot of the row.
fn draw_button_row(hdc: HDC, rc: RECT, active: &ActiveMenuRenderState) {
    let row = Rect {
        left: rc.left,
        top: rc.top,
        right: rc.right,
        bottom: rc.bottom,
    };
    let glyphs = [
        (GLYPH_PREVIOUS, active.has_previous),
        (
            if active.paused {
                GLYPH_PLAY
            } else {
                GLYPH_PAUSE
            },
            true,
        ),
        (GLYPH_NEXT, true),
        (
            if active.muted {
                GLYPH_MUTE
            } else {
                GLYPH_VOLUME
            },
            true,
        ),
    ];
    // SAFETY: `hdc` is the menu DC of the current `WM_DRAWITEM`; the icon font outlives the call
    // and is deselected before returning.
    unsafe {
        let old_font = SelectObject(hdc, HGDIOBJ(active.font_icons.0.0));
        let _ = SetBkMode(hdc, TRANSPARENT);
        for (i, (glyph, enabled)) in glyphs.into_iter().enumerate() {
            let slot = tray_layout::button_slot(row, ROW_BUTTONS, i);
            let mut slot_rc = RECT {
                left: slot.left,
                top: slot.top,
                right: slot.right,
                bottom: slot.bottom,
            };
            let _ = SetTextColor(
                hdc,
                if enabled {
                    COLOR_MENU_TEXT
                } else {
                    COLOR_MENU_DIM
                },
            );
            let mut text = [glyph];
            let _ = DrawTextW(
                hdc,
                &mut text,
                &mut slot_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
        let _ = SelectObject(hdc, old_font);
    }
}

/// Decodes the still picture at `path` scaled to fit `max_w` x `max_h` into a premultiplied
/// BGRA DIB section. Runs only when the menu opens; any failure gives `None` (title only).
fn decode_preview(path: &Path, max_w: i32, max_h: i32) -> Option<PreviewBitmap> {
    let _com = ComScope::enter();
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: COM is initialized on this thread for the scope of `_com`, which drops after every
    // COM object below. `wide` is NUL-terminated and outlives the call that reads it. The DIB
    // section holds `stride * height` bytes, exactly the slice `CopyPixels` fills.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR::from_raw(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let (mut image_w, mut image_h) = (0u32, 0u32);
        frame.GetSize(&mut image_w, &mut image_h).ok()?;
        // A preview file comes with the wallpaper; refuse sizes no real preview has.
        if u64::from(image_w) * u64::from(image_h) > MAX_PREVIEW_PIXELS {
            return None;
        }
        let fit = tray_layout::fit_centered(
            Rect {
                left: 0,
                top: 0,
                right: max_w,
                bottom: max_h,
            },
            image_w,
            image_h,
        )?;
        let (w, h) = (fit.width(), fit.height());
        let scaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(
                &frame,
                w.unsigned_abs(),
                h.unsigned_abs(),
                WICBitmapInterpolationModeFant,
            )
            .ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None::<&IWICPalette>,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;

        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                // Negative height: rows top-down, as WIC writes them.
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bitmap =
            OwnedBitmap(CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?);
        if bits.is_null() {
            return None;
        }
        let stride = w.unsigned_abs() * 4;
        let len = stride as usize * h.unsigned_abs() as usize;
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u8>(), len);
        converter
            .CopyPixels(std::ptr::null(), stride, pixels)
            .ok()?;
        Some(PreviewBitmap {
            bitmap,
            width: w,
            height: h,
        })
    }
}

fn show_dark_tray_menu(hwnd: HWND, state_cell: &RefCell<TraySharedState>) -> Option<TrayCommand> {
    let mut pt = POINT::default();
    // SAFETY: `GetCursorPos` writes the current screen cursor coordinates.
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let dpi = dpi_at_point(pt);

    let (has_ui, paused, muted, has_playlists, labels, menu_state) = {
        let st = state_cell.borrow();
        (
            st.has_ui,
            st.paused,
            st.muted,
            st.has_playlists,
            st.labels.clone(),
            st.menu.clone(),
        )
    };
    let items = build_menu_items(has_ui, paused, muted, has_playlists, &labels, &menu_state);
    let width = if has_ui {
        MENU_WIDTH_RICH
    } else {
        MENU_WIDTH_PLAIN
    };
    // Decoded now and freed when the menu closes: nothing is kept while it is closed.
    let preview = if has_ui && menu_state.title.is_some() {
        menu_state.preview.as_deref().and_then(|path| {
            decode_preview(
                path,
                scale_px(width - 2 * PREVIEW_PAD, dpi),
                preview_box_height(width, dpi),
            )
        })
    } else {
        None
    };

    let render_state = ActiveMenuRenderState {
        items,
        dpi,
        width,
        paused,
        muted,
        has_previous: !menu_state.recents.is_empty(),
        preview,
        button_row_pos: None,
        button_row_rect: Cell::new(None),
        font_regular: OwnedFont::segoe_ui(scale_px(13, dpi), 400),
        font_bold: OwnedFont::segoe_ui(scale_px(13, dpi), 600),
        font_icons: OwnedFont::with_face("Segoe MDL2 Assets", scale_px(16, dpi), 400),
        font_chevron: OwnedFont::with_face("Segoe MDL2 Assets", scale_px(10, dpi), 400),
        brush_bg: OwnedBrush::solid(COLOR_MENU_BG),
        brush_hover: OwnedBrush::solid(COLOR_MENU_HOVER),
        brush_sep: OwnedBrush::solid(COLOR_MENU_SEP),
        pen_check: OwnedPen::solid(scale_px(1, dpi).max(1), COLOR_MENU_CHECK),
    };
    let bg_brush_raw = render_state.brush_bg.0;
    let has_previous = render_state.has_previous;
    // (index, id, kind) of every row; read once so no borrow is held while building the menu.
    let rows: Vec<(usize, usize, ItemKind)> = render_state
        .items
        .iter()
        .enumerate()
        .map(|(i, item)| (i, item.id, item.kind))
        .collect();

    // Install active menu state while `TrackPopupMenu` pumps `WM_MEASUREITEM` / `WM_DRAWITEM`.
    // Drop `RefMut` immediately before entering `TrackPopupMenu` so re-entrant `try_borrow()` succeeds.
    state_cell.borrow_mut().active_menu = Some(render_state);

    // SAFETY: `CreatePopupMenu` returns an `HMENU` owned by `OwnedMenu` RAII guard.
    let raw_menu = unsafe { CreatePopupMenu() }.ok();
    let Some(raw_menu) = raw_menu else {
        state_cell.borrow_mut().active_menu = None;
        return None;
    };
    let menu = OwnedMenu(raw_menu);
    let menu_info = MENUINFO {
        cbSize: size_of::<MENUINFO>() as u32,
        fMask: MIM_BACKGROUND | MIM_STYLE,
        dwStyle: MNS_NOCHECK,
        hbrBack: bg_brush_raw,
        ..Default::default()
    };

    // SAFETY: All handles (`menu.0`, the submenu, `bg_brush_raw`, `hwnd`) remain valid throughout
    // `TrackPopupMenu`. For `MF_OWNERDRAW`, Win32 stores `lpNewItem` verbatim as `itemData`
    // without dereferencing it. A submenu appended with `MF_POPUP` belongs to `menu` and is
    // destroyed with it; until then `OwnedMenu` owns it.
    let chosen = unsafe {
        let _ = SetMenuInfo(menu.0, &menu_info);

        let mut position = 0u32;
        let mut button_row_pos = None;
        for &(idx, id, kind) in &rows {
            let data = PCWSTR::from_raw(idx as *const u16);
            match kind {
                ItemKind::Recent => continue,
                ItemKind::Submenu => {
                    let Ok(raw_sub) = CreatePopupMenu() else {
                        continue;
                    };
                    let sub = OwnedMenu(raw_sub);
                    let _ = SetMenuInfo(sub.0, &menu_info);
                    for &(sub_idx, sub_id, _) in
                        rows.iter().filter(|(_, _, k)| *k == ItemKind::Recent)
                    {
                        let _ = AppendMenuW(
                            sub.0,
                            MF_OWNERDRAW | MF_ENABLED,
                            sub_id,
                            PCWSTR::from_raw(sub_idx as *const u16),
                        );
                    }
                    if AppendMenuW(
                        menu.0,
                        MF_OWNERDRAW | MF_POPUP | MF_ENABLED,
                        sub.0.0 as usize,
                        data,
                    )
                    .is_ok()
                    {
                        // Now owned by `menu`.
                        std::mem::forget(sub);
                    } else {
                        continue;
                    }
                }
                ItemKind::Separator | ItemKind::Preview => {
                    let _ = AppendMenuW(menu.0, MF_OWNERDRAW | MF_DISABLED | MF_GRAYED, id, data);
                }
                ItemKind::Buttons => {
                    button_row_pos = Some(position);
                    let _ = AppendMenuW(menu.0, MF_OWNERDRAW | MF_ENABLED, id, data);
                }
                ItemKind::Text => {
                    let _ = AppendMenuW(menu.0, MF_OWNERDRAW | MF_ENABLED, id, data);
                }
            }
            position += 1;
        }
        if let Some(active) = state_cell.borrow_mut().active_menu.as_mut() {
            active.button_row_pos = button_row_pos;
        }

        // Per Microsoft Learn (Q135788), call `SetForegroundWindow` before `TrackPopupMenu`
        // and post `WM_NULL` afterward so clicking outside cleanly dismisses the menu.
        let _ = SetForegroundWindow(hwnd);
        let res = TrackPopupMenu(
            menu.0,
            TPM_LEFTBUTTON | TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        res
    };

    // Release menu first so Windows no longer references `bg_brush_raw`, then drop GDI resources
    // and the preview bitmap.
    drop(menu);
    let row_rect = state_cell
        .borrow_mut()
        .active_menu
        .take()
        .and_then(|active| active.button_row_rect.get());

    let chosen = usize::try_from(chosen.0).unwrap_or(0);
    if chosen == CMD_BUTTON_ROW {
        let row = row_rect.map(|rc| Rect {
            left: rc.left,
            top: rc.top,
            right: rc.right,
            bottom: rc.bottom,
        })?;
        return click_points()
            .into_iter()
            .find_map(|p| tray_layout::button_at(row, ROW_BUTTONS, p.x, p.y))
            .and_then(|i| row_button_command(i, has_previous));
    }
    command_for_id(chosen)
}

/// Where the click that closed the menu was: the position of the last message the menu loop
/// read, then the cursor now.
fn click_points() -> [POINT; 2] {
    // SAFETY: `GetMessagePos` has no preconditions; it packs signed 16-bit screen coordinates.
    let packed = unsafe { GetMessagePos() };
    let from_message = POINT {
        x: i32::from((packed & 0xFFFF) as u16 as i16),
        y: i32::from((packed >> 16) as u16 as i16),
    };
    let mut cursor = POINT::default();
    // SAFETY: `GetCursorPos` writes the current screen cursor coordinates.
    unsafe {
        let _ = GetCursorPos(&mut cursor);
    }
    [from_message, cursor]
}

fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_icon_registers_updates_polls_and_removes_cleanly() {
        // On interactive Windows desktops `Shell_NotifyIconW` succeeds; tolerate headless sessions
        // where explorer taskbar is absent while still exercising the full lifecycle when present.
        if let Ok(mut tray) = SystemTrayIcon::new("frame-rust test") {
            tray.update_status(true, false, "frame-rust paused");
            assert!(tray.poll_commands().is_empty());
        }
    }

    #[test]
    fn a_left_click_asks_for_the_window_once_even_when_doubled() {
        use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
        let Ok(mut tray) = SystemTrayIcon::new_with_ui("frame-rust click test") else {
            return;
        };
        for event in [WM_LBUTTONUP, WM_LBUTTONDBLCLK, WM_LBUTTONUP] {
            // SAFETY: The tray's own message window, on its own thread.
            unsafe {
                SendMessageW(
                    tray.hwnd.raw(),
                    WM_TRAY_CALLBACK,
                    Some(WPARAM(0)),
                    Some(LPARAM(event as isize)),
                );
            }
        }
        assert_eq!(tray.poll_commands(), [TrayCommand::OpenUi]);
    }

    fn ids(items: &[TrayMenuItem]) -> Vec<(usize, ItemKind)> {
        items.iter().map(|i| (i.id, i.kind)).collect()
    }

    #[test]
    fn the_ui_menu_has_preview_buttons_and_recents() {
        let menu = TrayMenuState {
            title: Some("Forest".into()),
            preview: None,
            recents: vec!["Ocean".into(), "City".into()],
        };
        let items = build_menu_items(true, true, true, true, &TrayLabels::default(), &menu);
        assert_eq!(
            ids(&items),
            [
                (0, ItemKind::Preview),
                (CMD_BUTTON_ROW, ItemKind::Buttons),
                (0, ItemKind::Separator),
                (CMD_OPEN_UI, ItemKind::Text),
                (0, ItemKind::Separator),
                (CMD_NEXT_PLAYLIST, ItemKind::Text),
                (0, ItemKind::Submenu),
                (CMD_RECENT_BASE, ItemKind::Recent),
                (CMD_RECENT_BASE + 1, ItemKind::Recent),
                (CMD_RELOAD, ItemKind::Text),
                (0, ItemKind::Separator),
                (CMD_EXIT, ItemKind::Text),
            ]
        );
        assert_eq!(items[0].label, encode_wide("Forest"));
        assert!(items[3].is_primary);
        assert_eq!(items[6].label, encode_wide("Recent Wallpapers"));
        assert_eq!(items[8].label, encode_wide("City"));
    }

    #[test]
    fn the_ui_menu_without_a_wallpaper_or_recents_stays_short() {
        let items = build_menu_items(
            true,
            false,
            false,
            false,
            &TrayLabels::default(),
            &TrayMenuState::default(),
        );
        assert_eq!(
            ids(&items),
            [
                (CMD_BUTTON_ROW, ItemKind::Buttons),
                (0, ItemKind::Separator),
                (CMD_OPEN_UI, ItemKind::Text),
                (0, ItemKind::Separator),
                (CMD_RELOAD, ItemKind::Text),
                (0, ItemKind::Separator),
                (CMD_EXIT, ItemKind::Text),
            ]
        );
    }

    #[test]
    fn worker_menus_keep_pause_and_mute_rows() {
        let items = build_menu_items(
            false,
            true,
            true,
            true,
            &TrayLabels::default(),
            &TrayMenuState::default(),
        );
        assert_eq!(items.len(), 5);
        assert_eq!(items[0].id, CMD_TOGGLE_PAUSE);
        assert!(items[0].checked);
        assert_eq!(items[0].label, encode_wide("Resume"));
        assert_eq!(items[1].id, CMD_TOGGLE_MUTE);
        assert!(items[1].checked);
        assert_eq!(items[4].id, CMD_EXIT);
    }

    #[test]
    fn menu_ids_and_buttons_map_to_commands() {
        assert_eq!(
            command_for_id(CMD_RECENT_BASE),
            Some(TrayCommand::OpenRecent(0))
        );
        assert_eq!(
            command_for_id(CMD_RECENT_BASE + MAX_RECENTS - 1),
            Some(TrayCommand::OpenRecent(9))
        );
        assert_eq!(command_for_id(CMD_RECENT_BASE + MAX_RECENTS), None);
        assert_eq!(command_for_id(CMD_BUTTON_ROW), None);
        assert_eq!(command_for_id(0), None);
        assert_eq!(
            row_button_command(0, true),
            Some(TrayCommand::PreviousWallpaper)
        );
        assert_eq!(row_button_command(0, false), None);
        assert_eq!(row_button_command(1, false), Some(TrayCommand::TogglePause));
        assert_eq!(
            row_button_command(2, false),
            Some(TrayCommand::NextWallpaper)
        );
        assert_eq!(row_button_command(3, false), Some(TrayCommand::ToggleMute));
        assert_eq!(row_button_command(4, true), None);
    }

    #[test]
    fn tray_labels_default_to_english_and_accept_localized_overrides() {
        let defaults = TrayLabels::default();
        assert_eq!(defaults.open_ui, "Open frame-rust");
        assert_eq!(defaults.pause, "Pause");
        assert_eq!(defaults.resume, "Resume");
        assert_eq!(defaults.mute, "Mute");
        assert_eq!(defaults.unmute, "Unmute");
        assert_eq!(defaults.next_wallpaper, "Next Wallpaper");
        assert_eq!(defaults.reload, "Reload");
        assert_eq!(defaults.exit, "Exit");
        assert_eq!(defaults.recents, "Recent Wallpapers");

        let localized = TrayLabels {
            open_ui: "打开 frame-rust".to_string(),
            pause: "暂停".to_string(),
            resume: "继续".to_string(),
            mute: "静音".to_string(),
            unmute: "取消静音".to_string(),
            next_wallpaper: "下一张壁纸".to_string(),
            next_playlist: "下一个播放列表".to_string(),
            reload: "重新加载".to_string(),
            exit: "退出".to_string(),
            recents: "最近的壁纸".to_string(),
        };
        let menu = TrayMenuState {
            title: None,
            preview: None,
            recents: vec!["a".into()],
        };
        let items = build_menu_items(true, false, false, false, &localized, &menu);
        assert_eq!(items[2].label, encode_wide("打开 frame-rust"));
        assert_eq!(items[4].label, encode_wide("最近的壁纸"));
        assert_eq!(items[6].label, encode_wide("重新加载"));
        assert_eq!(items[8].label, encode_wide("退出"));
        let worker = build_menu_items(false, false, false, false, &localized, &menu);
        assert_eq!(worker[0].label, encode_wide("暂停"));
        assert_eq!(worker[1].label, encode_wide("静音"));
    }
}
