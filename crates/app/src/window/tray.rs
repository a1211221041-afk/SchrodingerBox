//! Native Windows system tray controller (`M5-05`) built directly on `Shell_NotifyIconW`,
//! `CreatePopupMenu`, `TrackPopupMenu`, and a hidden message window (`CreateWindowExW`).
//!
//! Design guarantees:
//! - Zero tray thread / zero hidden HWND in default `DesktopCoupled` mode.
//! - Event-driven Win32 `GetMessageW` loop + bounded `flume` command channel (0% idle CPU, zero polling).
//! - Dynamic tooltip and 3 fixed context-menu items:
//!   1. 「打开薛定谔的魔盒」 (also triggered by left double-click)
//!   2. 「关闭后台被控模式」 / 「开启后台被控模式」
//!   3. 「彻底退出」
//! - Automatic re-registration on `TaskbarCreated` (Explorer restart).
//! - Idempotent `NIM_DELETE` + `DestroyWindow` + `UnregisterClassW` teardown preventing ghost icons.

use std::fmt;

/// Bounded command channel capacity from the Win32 tray thread back to GPUI.
pub const TRAY_COMMAND_CHANNEL_CAPACITY: usize = 16;

/// Win32 context menu command ID: restore or reopen the main workbench window.
#[cfg(any(windows, test))]
pub const MENU_ID_OPEN_WORKBENCH: u32 = 1001;
/// Win32 context menu command ID: toggle `background_host_mode`.
#[cfg(any(windows, test))]
pub const MENU_ID_TOGGLE_BACKGROUND_MODE: u32 = 1002;
/// Win32 context menu command ID: remove tray icon, shut down `CoreRuntime`, and quit completely.
#[cfg(any(windows, test))]
pub const MENU_ID_QUIT_COMPLETELY: u32 = 1003;

/// Fixed notification icon identifier owned by our hidden tray window.
#[cfg(windows)]
pub const TRAY_ICON_UID: u32 = 1;

/// Logical commands emitted by the Windows system tray back to the GPUI app loop (`M5-05`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))] // Only the native tray produces these commands.
pub enum TrayCommand {
    OpenWorkbench,
    ToggleBackgroundHostMode,
    QuitCompletely,
}

/// Mouse interaction classified from the tray callback `lparam` message (`M5-05`).
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayMouseAction {
    OpenWorkbench,
    ShowContextMenu,
}

/// Declarative menu item entry rendered inside the Win32 popup context menu.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuItemSpec {
    pub id: u32,
    pub label: &'static str,
    pub separator_before: bool,
}

/// Pure tray registration state machine used to derive exact `NIM_ADD` / `NIM_MODIFY` / `NIM_DELETE`
/// transitions and prevent redundant Win32 shell calls or ghost icons.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayIconState {
    registered: bool,
    background_host_mode: bool,
    window_hidden: bool,
    tooltip: String,
}

/// Action required to synchronize OS tray state with [`TrayIconState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraySyncOp {
    NoOp,
    Register { tooltip: String },
    UpdateTooltip { tooltip: String },
    Remove,
}

impl TrayIconState {
    #[cfg(test)]
    pub const fn is_registered(&self) -> bool {
        self.registered
    }

    #[cfg(test)]
    pub fn tooltip(&self) -> &str {
        &self.tooltip
    }

    /// Reconciles desired `(background_host_mode, window_hidden)` and returns the exact shell op.
    pub fn sync(&mut self, background_host_mode: bool, window_hidden: bool) -> TraySyncOp {
        self.background_host_mode = background_host_mode;
        self.window_hidden = window_hidden;

        if !background_host_mode {
            if self.registered {
                self.registered = false;
                self.tooltip.clear();
                return TraySyncOp::Remove;
            }
            return TraySyncOp::NoOp;
        }

        let next_tooltip = build_tray_tooltip(background_host_mode, window_hidden);
        if !self.registered {
            self.registered = true;
            self.tooltip = next_tooltip.clone();
            TraySyncOp::Register {
                tooltip: next_tooltip,
            }
        } else if self.tooltip != next_tooltip {
            self.tooltip = next_tooltip.clone();
            TraySyncOp::UpdateTooltip {
                tooltip: next_tooltip,
            }
        } else {
            TraySyncOp::NoOp
        }
    }

    /// Idempotent forced teardown used during explicit quit / app shutdown.
    pub fn force_remove(&mut self) -> TraySyncOp {
        self.background_host_mode = false;
        if self.registered {
            self.registered = false;
            self.tooltip.clear();
            TraySyncOp::Remove
        } else {
            TraySyncOp::NoOp
        }
    }
}

/// Builds the fixed three-item system tray context menu specification (`M5-05`).
#[cfg(any(windows, test))]
pub fn build_tray_menu_items(background_host_mode: bool) -> [TrayMenuItemSpec; 3] {
    let toggle_label = if background_host_mode {
        "关闭后台被控模式"
    } else {
        "开启后台被控模式"
    };
    [
        TrayMenuItemSpec {
            id: MENU_ID_OPEN_WORKBENCH,
            label: "打开薛定谔的魔盒",
            separator_before: false,
        },
        TrayMenuItemSpec {
            id: MENU_ID_TOGGLE_BACKGROUND_MODE,
            label: toggle_label,
            separator_before: false,
        },
        TrayMenuItemSpec {
            id: MENU_ID_QUIT_COMPLETELY,
            label: "彻底退出",
            separator_before: true,
        },
    ]
}

/// Maps a Win32 popup menu command ID returned by `TrackPopupMenu` to a [`TrayCommand`].
#[cfg(any(windows, test))]
pub const fn map_menu_command_id(id: u32) -> Option<TrayCommand> {
    match id {
        MENU_ID_OPEN_WORKBENCH => Some(TrayCommand::OpenWorkbench),
        MENU_ID_TOGGLE_BACKGROUND_MODE => Some(TrayCommand::ToggleBackgroundHostMode),
        MENU_ID_QUIT_COMPLETELY => Some(TrayCommand::QuitCompletely),
        _ => None,
    }
}

/// Maps a Win32 tray callback mouse message (`lparam`) to a [`TrayMouseAction`].
#[cfg(any(windows, test))]
pub const fn map_tray_mouse_message(msg: u32) -> Option<TrayMouseAction> {
    const WM_LBUTTONDBLCLK_CODE: u32 = 0x0203;
    const WM_RBUTTONUP_CODE: u32 = 0x0205;
    const WM_CONTEXTMENU_CODE: u32 = 0x007B;

    match msg {
        WM_LBUTTONDBLCLK_CODE => Some(TrayMouseAction::OpenWorkbench),
        WM_RBUTTONUP_CODE | WM_CONTEXTMENU_CODE => Some(TrayMouseAction::ShowContextMenu),
        _ => None,
    }
}

/// Formats the dynamic Windows tray hover tooltip (`NOTIFYICONDATAW.szTip`, max 127 UTF-16 code units).
pub fn build_tray_tooltip(background_host_mode: bool, window_hidden: bool) -> String {
    if !background_host_mode {
        "薛定谔的魔盒".to_string()
    } else if window_hidden {
        "薛定谔的魔盒 · 后台被控运行中（主窗已隐藏）".to_string()
    } else {
        "薛定谔的魔盒 · 后台被控运行中".to_string()
    }
}

/// Encodes `text` as a NUL-terminated UTF-16 fixed buffer, truncating safely at code-unit boundary
/// without overflowing `N` (preserving the trailing NUL terminator when `N > 0`).
#[cfg(any(windows, test))]
pub fn encode_utf16_fixed<const N: usize>(text: &str) -> [u16; N] {
    let mut buf = [0u16; N];
    if N <= 1 {
        return buf;
    }
    let mut idx = 0usize;
    for unit in text.encode_utf16() {
        if idx + 1 >= N {
            break;
        }
        buf[idx] = unit;
        idx += 1;
    }
    buf[idx] = 0;
    buf
}

/// Encodes `text` as a NUL-terminated UTF-16 `Vec<u16>` for Win32 `PCWSTR` APIs.
#[cfg(windows)]
fn encode_utf16_nul(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Native Windows system tray controller owning the lazy hidden message window and `Shell_NotifyIconW`
/// lifecycle. Completely inert (zero thread, zero HWND, zero icon) when `background_host_mode == false`.
pub struct TrayController {
    command_tx: flume::Sender<TrayCommand>,
    state: TrayIconState,
    #[cfg(windows)]
    runtime: Option<windows_tray::Win32TrayRuntime>,
}

impl fmt::Debug for TrayController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrayController")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl TrayController {
    pub fn new(command_tx: flume::Sender<TrayCommand>) -> Self {
        Self {
            command_tx,
            state: TrayIconState::default(),
            #[cfg(windows)]
            runtime: None,
        }
    }

    #[cfg(all(test, windows))]
    pub fn is_registered(&self) -> bool {
        self.state.is_registered()
    }

    #[cfg(all(test, windows))]
    pub fn state(&self) -> &TrayIconState {
        &self.state
    }

    /// Synchronizes the OS system tray icon with `(background_host_mode, window_hidden)`.
    ///
    /// - `background_host_mode == false`: immediately executes `NIM_DELETE` and tears down the
    ///   hidden message window thread (idempotent).
    /// - `background_host_mode == true`: lazily spawns the Win32 tray thread and calls `NIM_ADD`,
    ///   or updates the tooltip via `NIM_MODIFY` when window visibility changes.
    pub fn sync(&mut self, background_host_mode: bool, window_hidden: bool) -> Result<(), String> {
        let op = self.state.sync(background_host_mode, window_hidden);
        #[cfg(windows)]
        {
            match op {
                TraySyncOp::NoOp => Ok(()),
                TraySyncOp::Register { tooltip } => {
                    if let Some(ref rt) = self.runtime {
                        rt.update_tooltip(tooltip, background_host_mode);
                        Ok(())
                    } else {
                        match windows_tray::Win32TrayRuntime::spawn(
                            self.command_tx.clone(),
                            tooltip,
                            background_host_mode,
                        ) {
                            Ok(rt) => {
                                self.runtime = Some(rt);
                                Ok(())
                            }
                            Err(err) => {
                                // Roll back logical registration state on OS failure.
                                let _ = self.state.force_remove();
                                Err(err)
                            }
                        }
                    }
                }
                TraySyncOp::UpdateTooltip { tooltip } => {
                    if let Some(ref rt) = self.runtime {
                        rt.update_tooltip(tooltip, background_host_mode);
                    }
                    Ok(())
                }
                TraySyncOp::Remove => {
                    if let Some(mut rt) = self.runtime.take() {
                        rt.shutdown();
                    }
                    Ok(())
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (&self.command_tx, op);
            Ok(())
        }
    }

    /// Idempotently removes the tray icon (`NIM_DELETE`) and joins the hidden message thread.
    pub fn shutdown(&mut self) {
        let _ = self.state.force_remove();
        #[cfg(windows)]
        if let Some(mut rt) = self.runtime.take() {
            rt.shutdown();
        }
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(windows)]
mod windows_tray {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CREATESTRUCTW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
        DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW,
        GetSystemMetrics, GetWindowLongPtrW, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR,
        LR_SHARED, LoadIconW, LoadImageW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON,
        SetForegroundWindow, SetWindowLongPtrW, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
        TrackPopupMenu, TranslateMessage, UnregisterClassW, WM_APP, WM_NCCREATE, WM_NCDESTROY,
        WM_NULL, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
    };
    use windows::core::PCWSTR;

    use super::{
        TRAY_ICON_UID, TrayCommand, TrayMouseAction, build_tray_menu_items, encode_utf16_fixed,
        encode_utf16_nul, map_menu_command_id, map_tray_mouse_message,
    };

    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    const WM_TRAY_UPDATE: u32 = WM_APP + 2;
    const WM_TRAY_QUIT: u32 = WM_APP + 3;

    static CLASS_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TraySharedState {
        tooltip: String,
        background_host_mode: bool,
    }

    struct WindowUserData {
        command_tx: flume::Sender<TrayCommand>,
        shared: Arc<Mutex<TraySharedState>>,
        taskbar_created_msg: u32,
        icon: HICON,
        icon_added: bool,
    }

    impl WindowUserData {
        fn build_nid(&self, hwnd: HWND, tooltip: &str) -> NOTIFYICONDATAW {
            NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: TRAY_ICON_UID,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                uCallbackMessage: WM_TRAY_CALLBACK,
                hIcon: self.icon,
                szTip: encode_utf16_fixed::<128>(tooltip),
                ..Default::default()
            }
        }

        fn add_icon(&mut self, hwnd: HWND) -> bool {
            let tooltip = self
                .shared
                .lock()
                .map(|g| g.tooltip.clone())
                .unwrap_or_default();
            let nid = self.build_nid(hwnd, &tooltip);
            let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
            if ok {
                self.icon_added = true;
            }
            ok
        }

        fn modify_icon(&mut self, hwnd: HWND) {
            let tooltip = self
                .shared
                .lock()
                .map(|g| g.tooltip.clone())
                .unwrap_or_default();
            let nid = self.build_nid(hwnd, &tooltip);
            if self.icon_added {
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                }
            } else {
                let _ = self.add_icon(hwnd);
            }
        }

        fn delete_icon(&mut self, hwnd: HWND) {
            if !self.icon_added {
                return;
            }
            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: TRAY_ICON_UID,
                ..Default::default()
            };
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.icon_added = false;
        }

        fn show_context_menu(&self, hwnd: HWND) {
            let bg_mode = self
                .shared
                .lock()
                .map(|g| g.background_host_mode)
                .unwrap_or(true);
            let items = build_tray_menu_items(bg_mode);

            let Ok(hmenu) = (unsafe { CreatePopupMenu() }) else {
                return;
            };

            for item in &items {
                if item.separator_before {
                    unsafe {
                        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
                    }
                }
                let wide = encode_utf16_nul(item.label);
                unsafe {
                    let _ = AppendMenuW(
                        hmenu,
                        MF_STRING,
                        item.id as usize,
                        PCWSTR::from_raw(wide.as_ptr()),
                    );
                }
            }

            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
                let _ = SetForegroundWindow(hwnd);
            }
            let selected = unsafe {
                TrackPopupMenu(
                    hmenu,
                    TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                    pt.x,
                    pt.y,
                    Some(0),
                    hwnd,
                    None,
                )
            };
            unsafe {
                // Per MSDN Q135788: post a benign message so subsequent clicks dismiss the menu cleanly.
                let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
                let _ = DestroyMenu(hmenu);
            }

            if selected.0 > 0
                && let Some(cmd) = map_menu_command_id(selected.0 as u32)
            {
                let _ = self.command_tx.try_send(cmd);
            }
        }
    }

    pub(super) struct Win32TrayRuntime {
        hwnd_raw: usize,
        shared: Arc<Mutex<TraySharedState>>,
        shutdown_sent: AtomicBool,
        worker: Option<JoinHandle<()>>,
    }

    impl Win32TrayRuntime {
        pub(super) fn spawn(
            command_tx: flume::Sender<TrayCommand>,
            initial_tooltip: String,
            background_host_mode: bool,
        ) -> Result<Self, String> {
            let shared = Arc::new(Mutex::new(TraySharedState {
                tooltip: initial_tooltip,
                background_host_mode,
            }));
            let shared_worker = Arc::clone(&shared);
            let (ready_tx, ready_rx) = flume::bounded::<Result<usize, String>>(1);

            let worker = thread::Builder::new()
                .name("workbench-win32-tray".to_string())
                .spawn(move || {
                    run_tray_message_loop(command_tx, shared_worker, ready_tx);
                })
                .map_err(|err| format!("failed to spawn Win32 tray thread: {err}"))?;

            match ready_rx.recv() {
                Ok(Ok(hwnd_raw)) => Ok(Self {
                    hwnd_raw,
                    shared,
                    shutdown_sent: AtomicBool::new(false),
                    worker: Some(worker),
                }),
                Ok(Err(err)) => {
                    let _ = worker.join();
                    Err(err)
                }
                Err(_) => {
                    let _ = worker.join();
                    Err("Win32 tray thread terminated before initialization completed".into())
                }
            }
        }

        pub(super) fn update_tooltip(&self, tooltip: String, background_host_mode: bool) {
            if let Ok(mut guard) = self.shared.lock() {
                guard.tooltip = tooltip;
                guard.background_host_mode = background_host_mode;
            }
            if !self.shutdown_sent.load(Ordering::Acquire) && self.hwnd_raw != 0 {
                let hwnd = HWND(self.hwnd_raw as *mut c_void);
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_TRAY_UPDATE, WPARAM(0), LPARAM(0));
                }
            }
        }

        pub(super) fn shutdown(&mut self) {
            if !self.shutdown_sent.swap(true, Ordering::AcqRel) && self.hwnd_raw != 0 {
                let hwnd = HWND(self.hwnd_raw as *mut c_void);
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_TRAY_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            if let Some(handle) = self.worker.take()
                && handle.thread().id() != thread::current().id()
            {
                let _ = handle.join();
            }
        }
    }

    impl Drop for Win32TrayRuntime {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    fn run_tray_message_loop(
        command_tx: flume::Sender<TrayCommand>,
        shared: Arc<Mutex<TraySharedState>>,
        ready_tx: flume::Sender<Result<usize, String>>,
    ) {
        let hmodule = match unsafe { GetModuleHandleW(None) } {
            Ok(m) => m,
            Err(err) => {
                let _ = ready_tx.send(Err(format!("GetModuleHandleW failed: {err}")));
                return;
            }
        };
        let hinstance: HINSTANCE = hmodule.into();

        let seq = CLASS_SEQ.fetch_add(1, Ordering::Relaxed);
        let class_name = format!("GPUIWorkbenchTrayWindow_{}_{}", std::process::id(), seq);
        let class_wide = encode_utf16_nul(&class_name);
        let title_wide = encode_utf16_nul("SchrodingerBox Tray");

        let wnd_class = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR::from_raw(class_wide.as_ptr()),
            ..Default::default()
        };
        let atom = unsafe { RegisterClassW(&wnd_class) };
        if atom == 0 {
            let _ = ready_tx.send(Err("RegisterClassW failed for tray window".into()));
            return;
        }

        let taskbar_wide = encode_utf16_nul("TaskbarCreated");
        let taskbar_created_msg =
            unsafe { RegisterWindowMessageW(PCWSTR::from_raw(taskbar_wide.as_ptr())) };

        let icon = load_tray_icon(hinstance);

        let user_data = Box::new(WindowUserData {
            command_tx,
            shared,
            taskbar_created_msg,
            icon,
            icon_added: false,
        });
        let user_data_ptr = Box::into_raw(user_data);

        let hwnd = match unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PCWSTR::from_raw(class_wide.as_ptr()),
                PCWSTR::from_raw(title_wide.as_ptr()),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance),
                Some(user_data_ptr as *const c_void),
            )
        } {
            Ok(h) => h,
            Err(err) => {
                // CreateWindowExW failed before WM_NCDESTROY; reclaim user_data and unregister class.
                unsafe {
                    drop(Box::from_raw(user_data_ptr));
                    let _ = UnregisterClassW(PCWSTR::from_raw(class_wide.as_ptr()), Some(hinstance));
                }
                let _ = ready_tx.send(Err(format!("CreateWindowExW failed: {err}")));
                return;
            }
        };

        // Register the initial tray icon immediately before signalling readiness.
        let added = unsafe {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowUserData;
            if !ptr.is_null() {
                (*ptr).add_icon(hwnd)
            } else {
                false
            }
        };
        if !added {
            unsafe {
                let _ = DestroyWindow(hwnd);
                let _ = UnregisterClassW(PCWSTR::from_raw(class_wide.as_ptr()), Some(hinstance));
            }
            let _ = ready_tx.send(Err("Shell_NotifyIconW(NIM_ADD) failed".into()));
            return;
        }

        let _ = ready_tx.send(Ok(hwnd.0 as usize));

        // Blocking Win32 message loop: zero busy-waiting while idle.
        let mut msg = MSG::default();
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = UnregisterClassW(PCWSTR::from_raw(class_wide.as_ptr()), Some(hinstance));
        }
    }

    fn load_tray_icon(hinstance: HINSTANCE) -> HICON {
        const APP_ICON_RESOURCE_ID: PCWSTR = PCWSTR(std::ptr::without_provenance::<u16>(1));
        let cx = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
        let cy = unsafe { GetSystemMetrics(SM_CYSMICON) }.max(16);
        if let Ok(handle) = unsafe {
            LoadImageW(
                Some(hinstance),
                APP_ICON_RESOURCE_ID,
                IMAGE_ICON,
                cx,
                cy,
                LR_DEFAULTCOLOR | LR_SHARED,
            )
        } && !handle.is_invalid()
        {
            return HICON(handle.0);
        }
        unsafe { LoadIconW(Some(hinstance), APP_ICON_RESOURCE_ID) }
            .or_else(|_| unsafe { LoadIconW(None, IDI_APPLICATION) })
            .unwrap_or_default()
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_NCCREATE {
            let cs = lparam.0 as *const CREATESTRUCTW;
            if !cs.is_null() {
                let user_ptr = unsafe { (*cs).lpCreateParams as isize };
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, user_ptr);
                }
            }
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }

        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowUserData };
        if !ptr.is_null() {
            let data = unsafe { &mut *ptr };
            match msg {
                WM_TRAY_CALLBACK => {
                    let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                    match map_tray_mouse_message(mouse_msg) {
                        Some(TrayMouseAction::OpenWorkbench) => {
                            let _ = data.command_tx.try_send(TrayCommand::OpenWorkbench);
                        }
                        Some(TrayMouseAction::ShowContextMenu) => {
                            data.show_context_menu(hwnd);
                        }
                        None => {}
                    }
                    return LRESULT(0);
                }
                WM_TRAY_UPDATE => {
                    data.modify_icon(hwnd);
                    return LRESULT(0);
                }
                WM_TRAY_QUIT => {
                    data.delete_icon(hwnd);
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                        PostQuitMessage(0);
                    }
                    return LRESULT(0);
                }
                WM_NCDESTROY => {
                    data.delete_icon(hwnd);
                    unsafe {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        drop(Box::from_raw(ptr));
                    }
                    return LRESULT(0);
                }
                other if data.taskbar_created_msg != 0 && other == data.taskbar_created_msg => {
                    // Windows Explorer restarted: re-add our tray icon cleanly.
                    data.icon_added = false;
                    let _ = data.add_icon(hwnd);
                    return LRESULT(0);
                }
                _ => {}
            }
        }

        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_menu_and_mouse_command_mappings_cover_all_required_actions() {
        let enabled_items = build_tray_menu_items(true);
        assert_eq!(enabled_items.len(), 3);
        assert_eq!(enabled_items[0].id, MENU_ID_OPEN_WORKBENCH);
        assert_eq!(enabled_items[0].label, "打开薛定谔的魔盒");
        assert_eq!(enabled_items[1].id, MENU_ID_TOGGLE_BACKGROUND_MODE);
        assert_eq!(enabled_items[1].label, "关闭后台被控模式");
        assert_eq!(enabled_items[2].id, MENU_ID_QUIT_COMPLETELY);
        assert_eq!(enabled_items[2].label, "彻底退出");
        assert!(enabled_items[2].separator_before);

        let disabled_items = build_tray_menu_items(false);
        assert_eq!(disabled_items[1].label, "开启后台被控模式");

        assert_eq!(
            map_menu_command_id(MENU_ID_OPEN_WORKBENCH),
            Some(TrayCommand::OpenWorkbench)
        );
        assert_eq!(
            map_menu_command_id(MENU_ID_TOGGLE_BACKGROUND_MODE),
            Some(TrayCommand::ToggleBackgroundHostMode)
        );
        assert_eq!(
            map_menu_command_id(MENU_ID_QUIT_COMPLETELY),
            Some(TrayCommand::QuitCompletely)
        );
        assert_eq!(map_menu_command_id(9999), None);

        assert_eq!(
            map_tray_mouse_message(0x0203), // WM_LBUTTONDBLCLK
            Some(TrayMouseAction::OpenWorkbench)
        );
        assert_eq!(
            map_tray_mouse_message(0x0205), // WM_RBUTTONUP
            Some(TrayMouseAction::ShowContextMenu)
        );
        assert_eq!(
            map_tray_mouse_message(0x007B), // WM_CONTEXTMENU
            Some(TrayMouseAction::ShowContextMenu)
        );
        assert_eq!(map_tray_mouse_message(0x0200), None); // WM_MOUSEMOVE
    }

    #[test]
    fn tray_icon_state_machine_registers_updates_and_removes_idempotently() {
        let mut state = TrayIconState::default();
        assert!(!state.is_registered());

        // Disabled mode stays unregistered (no-op).
        assert_eq!(state.sync(false, false), TraySyncOp::NoOp);
        assert!(!state.is_registered());

        // Enabling background mode registers icon with running tooltip.
        assert_eq!(
            state.sync(true, false),
            TraySyncOp::Register {
                tooltip: "薛定谔的魔盒 · 后台被控运行中".into(),
            }
        );
        assert!(state.is_registered());

        // Repeating same state is a no-op.
        assert_eq!(state.sync(true, false), TraySyncOp::NoOp);

        // Hiding window updates tooltip dynamically.
        assert_eq!(
            state.sync(true, true),
            TraySyncOp::UpdateTooltip {
                tooltip: "薛定谔的魔盒 · 后台被控运行中（主窗已隐藏）".into(),
            }
        );

        // Restoring window updates tooltip back.
        assert_eq!(
            state.sync(true, false),
            TraySyncOp::UpdateTooltip {
                tooltip: "薛定谔的魔盒 · 后台被控运行中".into(),
            }
        );

        // Disabling background mode emits Remove, and second disable / force_remove is NoOp.
        assert_eq!(state.sync(false, false), TraySyncOp::Remove);
        assert!(!state.is_registered());
        assert_eq!(state.sync(false, false), TraySyncOp::NoOp);
        assert_eq!(state.force_remove(), TraySyncOp::NoOp);
    }

    #[test]
    fn utf16_fixed_encoder_null_terminates_and_safely_truncates() {
        let short = encode_utf16_fixed::<16>("GPUI");
        assert_eq!(&short[..5], &[b'G' as u16, b'P' as u16, b'U' as u16, b'I' as u16, 0]);

        let long_text = "后台被控运行中".repeat(40);
        let truncated = encode_utf16_fixed::<128>(&long_text);
        assert_eq!(truncated[127], 0, "must preserve trailing NUL terminator");
        assert_ne!(truncated[126], 0, "must fill up to N-1 code units");
    }

    #[cfg(windows)]
    #[test]
    fn win32_tray_controller_registers_updates_and_removes_cleanly_without_ghost_icon() {
        let (tx, _rx) = flume::bounded::<TrayCommand>(TRAY_COMMAND_CHANNEL_CAPACITY);
        let mut controller = TrayController::new(tx);
        assert!(!controller.is_registered());

        // Default DesktopCoupled sync is a zero-resource no-op.
        controller.sync(false, false).expect("disabled sync ok");
        assert!(!controller.is_registered());

        // Enable background host mode -> real Win32 Shell_NotifyIconW(NIM_ADD).
        // In non-interactive headless sessions without an Explorer shell taskbar, Shell_NotifyIconW
        // can legitimately return FALSE; accept either real registration or clean rollback.
        match controller.sync(true, false) {
            Ok(()) => {
                assert!(controller.is_registered());
                controller
                    .sync(true, true)
                    .expect("update tooltip while hidden");
                assert!(controller.is_registered());
                assert!(controller.state().tooltip().contains("主窗已隐藏"));

                // Disabling immediately executes NIM_DELETE and joins thread; repeating is idempotent.
                controller.sync(false, false).expect("disable removes icon");
                assert!(!controller.is_registered());
                controller.shutdown();
                assert!(!controller.is_registered());
            }
            Err(err) => {
                assert!(!controller.is_registered());
                assert!(
                    err.contains("Shell_NotifyIconW"),
                    "unexpected tray init error: {err}"
                );
            }
        }
    }
}
