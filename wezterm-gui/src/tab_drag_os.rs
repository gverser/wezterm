//! What dragging a tab out of its window needs from the system beyond what
//! the window crate offers: which window is under a point of the screen, a
//! window's frame, the work area of a monitor, bringing a window to the
//! front, and the see-through copy of the tab that follows the pointer.
//!
//! Only Windows has these. Elsewhere nothing is found and nothing is shown,
//! which leaves a tab to be dragged within its own window.
use crate::tab_drop::Edges;

/// A top-level window as the system knows it: an HWND on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeWindow(isize);

pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::{Edges, NativeWindow};
    use crate::termwindow::theme::palette;
    use ::window::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::ptr::{null, null_mut};
    use winapi::shared::minwindef::{FALSE, LPARAM, LRESULT, UINT, WPARAM};
    use winapi::shared::windef::{COLORREF, HFONT, HWND, POINT, RECT};
    use winapi::um::libloaderapi::GetModuleHandleW;
    use winapi::um::wingdi::{
        CreateFontW, CreateRoundRectRgn, CreateSolidBrush, DeleteObject, FillRgn, FrameRgn,
        SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
        DEFAULT_CHARSET, DEFAULT_PITCH, FF_DONTCARE, FW_NORMAL, OUT_DEFAULT_PRECIS, TRANSPARENT,
    };
    use winapi::um::winuser::{
        BeginPaint, ClientToScreen, CreateWindowExW, DefWindowProcW, DestroyWindow, DrawTextW,
        EndPaint, GetAncestor, GetClientRect, GetMonitorInfoW, GetWindowLongPtrW, GetWindowRect,
        MonitorFromPoint, RegisterClassW, ScreenToClient, SetForegroundWindow,
        SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, SetWindowRgn, WindowFromPoint,
        DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, GA_ROOT, GWLP_USERDATA,
        HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, MONITORINFO,
        MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW,
        WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    fn hwnd(window: NativeWindow) -> HWND {
        window.0 as HWND
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    thread_local! {
        /// The handle of every GUI window, taken when it was made. Asking
        /// a window for it borrows the window crate's state for it, which
        /// that window holds borrowed while it handles an event: a drag
        /// asks about the window it started in while that window handles
        /// a mouse move.
        static NATIVE: RefCell<BTreeMap<::window::Window, NativeWindow>> =
            RefCell::new(BTreeMap::new());
    }

    /// Notes the handle of a window just made, so that `native_window` can
    /// answer for it later. Not while that window handles an event.
    pub fn remember_native_window(window: &::window::Window) {
        let handle = match window.window_handle() {
            Ok(handle) => handle,
            Err(err) => {
                log::warn!("no handle for window {:?}: {:#}", window, err);
                return;
            }
        };
        if let RawWindowHandle::Win32(h) = handle.as_raw() {
            NATIVE.with(|native| {
                native
                    .borrow_mut()
                    .insert(window.clone(), NativeWindow(h.hwnd.get()))
            });
        }
    }

    pub fn forget_native_window(window: &::window::Window) {
        NATIVE.with(|native| native.borrow_mut().remove(window));
    }

    pub fn native_window(window: &::window::Window) -> Option<NativeWindow> {
        NATIVE.with(|native| native.borrow().get(window).copied())
    }

    /// The top-level window at screen point (`x`, `y`). See-through windows,
    /// the ghost of a dragged tab among them, are looked through.
    pub fn window_at(x: i32, y: i32) -> Option<NativeWindow> {
        unsafe {
            let found = WindowFromPoint(POINT { x, y });
            if found.is_null() {
                return None;
            }
            let root = GetAncestor(found, GA_ROOT);
            if root.is_null() {
                None
            } else {
                Some(NativeWindow(root as isize))
            }
        }
    }

    pub fn screen_to_client(window: NativeWindow, x: i32, y: i32) -> Option<(isize, isize)> {
        let mut point = POINT { x, y };
        if unsafe { ScreenToClient(hwnd(window), &mut point) } == 0 {
            return None;
        }
        Some((point.x as isize, point.y as isize))
    }

    /// How far each side of the window is from its client area.
    pub fn frame_of(window: NativeWindow) -> Option<Edges> {
        unsafe {
            let mut outer: RECT = std::mem::zeroed();
            let mut client: RECT = std::mem::zeroed();
            let mut origin = POINT { x: 0, y: 0 };
            if GetWindowRect(hwnd(window), &mut outer) == 0
                || GetClientRect(hwnd(window), &mut client) == 0
                || ClientToScreen(hwnd(window), &mut origin) == 0
            {
                return None;
            }
            Some(Edges {
                left: origin.x - outer.left,
                top: origin.y - outer.top,
                right: outer.right - (origin.x + client.right),
                bottom: outer.bottom - (origin.y + client.bottom),
            })
        }
    }

    /// The work area (the screen less the taskbar) of the monitor at
    /// (`x`, `y`), or of the one nearest it.
    pub fn work_area_at(x: i32, y: i32) -> Option<Edges> {
        unsafe {
            let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return None;
            }
            let work = info.rcWork;
            Some(Edges {
                left: work.left,
                top: work.top,
                right: work.right,
                bottom: work.bottom,
            })
        }
    }

    /// Brings the window to the front and gives it the keyboard. That is
    /// only granted while this process has the foreground, as it has when
    /// the user has just let go of the mouse over one of its windows;
    /// otherwise the window stays where it is rather than taking the
    /// foreground from another program.
    pub fn bring_to_front(window: NativeWindow) {
        unsafe {
            SetForegroundWindow(hwnd(window));
        }
    }

    const GHOST_CLASS: &str = "WezTermTabGhost";
    /// About 85% opaque.
    const GHOST_ALPHA: u8 = 217;

    fn colorref(rgb: u32) -> COLORREF {
        let (r, g, b) = ((rgb >> 16) & 0xff, (rgb >> 8) & 0xff, rgb & 0xff);
        r | (g << 8) | (b << 16)
    }

    /// What a ghost paints, kept with its window for WM_PAINT.
    struct GhostLook {
        title: Vec<u16>,
        font: HFONT,
        padding: i32,
        radius: i32,
    }

    impl Drop for GhostLook {
        fn drop(&mut self) {
            if !self.font.is_null() {
                unsafe {
                    DeleteObject(self.font as _);
                }
            }
        }
    }

    unsafe extern "system" fn ghost_proc(
        hwnd: HWND,
        msg: UINT,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            // Never in the way of the pointer, nor of the keyboard.
            WM_NCHITTEST => HTTRANSPARENT as LRESULT,
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            WM_PAINT => {
                paint_ghost(hwnd);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe fn paint_ghost(hwnd: HWND) {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        let look = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const GhostLook;
        if !hdc.is_null() && !look.is_null() {
            let look = &*look;
            let mut rect: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rect);

            let shape = CreateRoundRectRgn(
                0,
                0,
                rect.right + 1,
                rect.bottom + 1,
                look.radius,
                look.radius,
            );
            let background = CreateSolidBrush(colorref(palette::RAISED));
            let edge = CreateSolidBrush(colorref(palette::ACCENT));
            FillRgn(hdc, shape, background);
            FrameRgn(hdc, shape, edge, 1, 1);
            DeleteObject(edge as _);
            DeleteObject(background as _);
            DeleteObject(shape as _);

            SetBkMode(hdc, TRANSPARENT as i32);
            SetTextColor(hdc, colorref(palette::TEXT_STRONG));
            let old = SelectObject(hdc, look.font as _);
            let mut text = RECT {
                left: rect.left + look.padding,
                right: rect.right - look.padding,
                ..rect
            };
            DrawTextW(
                hdc,
                look.title.as_ptr(),
                look.title.len() as i32,
                &mut text,
                DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            SelectObject(hdc, old);
        }
        EndPaint(hwnd, &ps);
    }

    fn register_ghost_class() -> bool {
        let class = wide(GHOST_CLASS);
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(ghost_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: unsafe { GetModuleHandleW(null()) },
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
        };
        if unsafe { RegisterClassW(&wc) } != 0 {
            return true;
        }
        // Registered by an earlier ghost.
        std::io::Error::last_os_error().raw_os_error()
            == Some(winapi::shared::winerror::ERROR_CLASS_ALREADY_EXISTS as i32)
    }

    /// The see-through copy of a dragged tab that follows the pointer, over
    /// every window and inside or outside the one the drag started in. It
    /// never takes the keyboard and the pointer goes through it. Gone when
    /// dropped.
    pub struct TabGhost {
        hwnd: HWND,
        look: *mut GhostLook,
    }

    impl TabGhost {
        /// A ghost `width` x `height` pixels showing `title` in text
        /// `font_px` pixels high; hidden until `move_to`.
        pub fn new(title: &str, width: i32, height: i32, font_px: i32, scale: f32) -> Option<Self> {
            if !register_ghost_class() {
                log::warn!(
                    "registering the tab ghost window class: {}",
                    std::io::Error::last_os_error()
                );
                return None;
            }
            let class = wide(GHOST_CLASS);
            let name = wide("");
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_LAYERED
                        | WS_EX_TRANSPARENT
                        | WS_EX_TOPMOST
                        | WS_EX_TOOLWINDOW
                        | WS_EX_NOACTIVATE,
                    class.as_ptr(),
                    name.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    width.max(1),
                    height.max(1),
                    null_mut(),
                    null_mut(),
                    GetModuleHandleW(null()),
                    null_mut(),
                )
            };
            if hwnd.is_null() {
                log::warn!(
                    "making the tab ghost window: {}",
                    std::io::Error::last_os_error()
                );
                return None;
            }
            let face = wide("Segoe UI");
            let font = unsafe {
                CreateFontW(
                    -font_px.max(1),
                    0,
                    0,
                    0,
                    FW_NORMAL,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    DEFAULT_PITCH | FF_DONTCARE,
                    face.as_ptr(),
                )
            };
            let radius = (6. * scale).round() as i32;
            let look = Box::into_raw(Box::new(GhostLook {
                title: title.encode_utf16().collect(),
                font,
                padding: (10. * scale).round() as i32,
                radius,
            }));
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, look as isize);
                SetLayeredWindowAttributes(hwnd, 0, GHOST_ALPHA, LWA_ALPHA);
                // The system owns the region from here on.
                let shape = CreateRoundRectRgn(0, 0, width + 1, height + 1, radius, radius);
                SetWindowRgn(hwnd, shape, FALSE);
            }
            Some(Self { hwnd, look })
        }

        /// Shows it with its top left at screen point (`x`, `y`).
        pub fn move_to(&self, x: i32, y: i32) {
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    x,
                    y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    }

    impl Drop for TabGhost {
        fn drop(&mut self) {
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                DestroyWindow(self.hwnd);
                drop(Box::from_raw(self.look));
            }
        }
    }

    impl std::fmt::Debug for TabGhost {
        fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "TabGhost({:?})", self.hwnd)
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{Edges, NativeWindow};

    pub fn remember_native_window(_window: &::window::Window) {}

    pub fn forget_native_window(_window: &::window::Window) {}

    pub fn native_window(_window: &::window::Window) -> Option<NativeWindow> {
        None
    }

    pub fn window_at(_x: i32, _y: i32) -> Option<NativeWindow> {
        None
    }

    pub fn screen_to_client(_window: NativeWindow, _x: i32, _y: i32) -> Option<(isize, isize)> {
        None
    }

    pub fn frame_of(_window: NativeWindow) -> Option<Edges> {
        None
    }

    pub fn work_area_at(_x: i32, _y: i32) -> Option<Edges> {
        None
    }

    pub fn bring_to_front(_window: NativeWindow) {}

    #[derive(Debug)]
    pub struct TabGhost;

    impl TabGhost {
        pub fn new(
            _title: &str,
            _width: i32,
            _height: i32,
            _font_px: i32,
            _scale: f32,
        ) -> Option<Self> {
            None
        }

        pub fn move_to(&self, _x: i32, _y: i32) {}
    }
}
