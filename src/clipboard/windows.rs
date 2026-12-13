//! Windows side: a message-only window listens for `WM_CLIPBOARDUPDATE`,
//! reads and writes the native clipboard formats (Unicode text, HTML, RTF,
//! file drops, PNG/DIB images), types paste with `SendInput` and provides
//! Win+V (`RegisterHotKey`, or a keyboard hook since Explorer owns Win+V).

mod caret;

use std::{
    cell::{Cell, RefCell},
    io::Cursor,
    ptr::{null, null_mut},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicPtr, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{GlobalFree, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        BI_BITFIELDS, ClientToScreen, GetMonitorInfoW, LCS_GM_IMAGES, MONITOR_DEFAULTTONEAREST, MONITORINFO,
        MonitorFromPoint,
    },
    System::{
        DataExchange::{
            AddClipboardFormatListener, CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
            GetClipboardOwner, IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
        },
        LibraryLoader::GetModuleHandleW,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT, DROPEFFECT_COPY},
        Threading::GetCurrentThreadId,
    },
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
            MOD_NOREPEAT, MOD_WIN, RegisterHotKey, SendInput, VK_CONTROL, VK_INSERT, VK_LWIN, VK_MENU, VK_RWIN,
            VK_SHIFT,
        },
        Shell::{
            DROPFILES, DragQueryFileW, NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
            Shell_NotifyIconW,
        },
        WindowsAndMessaging::{
            CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GUITHREADINFO, GetClassNameW,
            GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetMessageW, GetWindowRect, GetWindowThreadProcessId,
            HWND_MESSAGE, IDI_APPLICATION, KBDLLHOOKSTRUCT, KillTimer, LLKHF_INJECTED, LoadIconW, MSG, PostMessageW,
            RegisterClassW, SetForegroundWindow, SetTimer, SetWindowsHookExW, TranslateMessage, WH_KEYBOARD_LL, WM_APP,
            WM_CLIPBOARDUPDATE, WM_HOTKEY, WM_KEYDOWN, WM_SYSKEYDOWN, WM_TIMER, WNDCLASSW,
        },
    },
};

use super::{
    Command, CommandSender, CursorPos, Event, EventSink, Formats, MARKER_MIME, MAX_FORMAT_BYTES, Screen, find,
    uri_list, uri_paths,
};
use crate::history;

const WM_COMMAND_QUEUED: u32 = WM_APP;
const WM_TOGGLE: u32 = WM_APP + 1;
const WM_NOTIFY_USER: u32 = WM_APP + 2;
const TIMER_PASTE: usize = 1;
const TIMER_NOTIFY_DONE: usize = 2;
const TIMER_READ: usize = 3;
/// Clipboard changes are read a moment later: apps that render formats on
/// demand (OLE, .NET) are still busy with the clipboard right after.
const READ_DELAY_MS: u32 = 120;
const VK_V: u16 = b'V' as u16;
/// Unassigned virtual key, typed so a swallowed Win+V doesn't open Start.
const VK_DUMMY: u16 = 0xE8;

static HWND_SELF: AtomicUsize = AtomicUsize::new(0);
static TARGET: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(null_mut());
static SINK: OnceLock<EventSink> = OnceLock::new();

struct State {
    rx: mpsc::Receiver<Command>,
    sink: EventSink,
    caret: caret::Probe,
    owned: bool,
    paste_deadline: Option<Instant>,
    html: u32,
    rtf: u32,
    png: u32,
    drop_effect: u32,
    marker: u32,
    /// Formats with which apps (password managers) ask not to be recorded.
    exclude: [u32; 2],
    can_include: u32,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn hwnd() -> HWND {
    HWND_SELF.load(Ordering::Relaxed) as HWND
}

/// Closing a topmost window can activate a different app in the Z order.
/// Only hand focus back if our UI thread still owns the foreground window.
pub fn restore_focus() {
    let target = TARGET.load(Ordering::Relaxed);
    // SAFETY: Windows validates both handles. Never attach to another input queue.
    unsafe {
        if !target.is_null() && GetWindowThreadProcessId(GetForegroundWindow(), null_mut()) == GetCurrentThreadId() {
            SetForegroundWindow(target);
        }
    }
}

pub fn spawn(sink: EventSink) {
    std::thread::Builder::new()
        .name("windows-clipboard".into())
        .spawn(move || {
            if let Err(err) = run(sink.clone()) {
                tracing::error!("clipboard backend failed: {err}");
                sink(Event::Failed(err));
            }
        })
        .expect("failed to spawn clipboard thread");
}

fn register(name: &str) -> u32 {
    // SAFETY: NUL-terminated wide string.
    unsafe { RegisterClipboardFormatW(wide(name).as_ptr()) }
}

fn run(sink: EventSink) -> Result<(), String> {
    let class = wide("ClipstackClipboard");
    // SAFETY: plain Win32 setup of a message-only window owned by this thread.
    let hwnd = unsafe {
        let instance = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), instance, null())
    };
    if hwnd.is_null() {
        return Err("cannot create the clipboard window".into());
    }
    HWND_SELF.store(hwnd as usize, Ordering::Relaxed);
    let _ = SINK.set(sink.clone());
    // SAFETY: valid window handle.
    if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
        return Err("cannot listen to clipboard changes".into());
    }
    let (tx, rx) = mpsc::channel();
    STATE.with_borrow_mut(|s| {
        *s = Some(State {
            rx,
            sink: sink.clone(),
            caret: caret::Probe::start(),
            owned: false,
            paste_deadline: None,
            html: register("HTML Format"),
            rtf: register("Rich Text Format"),
            png: register("PNG"),
            drop_effect: register("Preferred DropEffect"),
            marker: register(MARKER_MIME),
            exclude: [register("ExcludeClipboardContentFromMonitorProcessing"), register("Clipboard Viewer Ignore")],
            can_include: register("CanIncludeInClipboardHistory"),
        })
    });
    register_hotkey(hwnd);

    let window = hwnd as usize;
    sink(Event::Ready(CommandSender::new(move |cmd| {
        // SAFETY: posting to our own window; it outlives the process.
        tx.send(cmd).is_ok() && unsafe { PostMessageW(window as HWND, WM_COMMAND_QUEUED, 0, 0) } != 0
    })));
    tracing::info!("clipboard backend ready (Windows)");
    with_state(State::on_update);
    message_loop();
    Ok(())
}

fn message_loop() {
    let mut msg = MSG::default();
    // SAFETY: standard message loop.
    unsafe {
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn with_state(f: impl FnOnce(&mut State)) {
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            f(s)
        }
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // SAFETY: timer on our own window (re-arming it restarts the delay).
        WM_CLIPBOARDUPDATE => unsafe {
            SetTimer(hwnd, TIMER_READ, READ_DELAY_MS, None);
        },
        WM_TIMER if wparam == TIMER_READ => {
            // SAFETY: our timer on our window.
            unsafe { KillTimer(hwnd, TIMER_READ) };
            with_state(State::on_update);
        }
        WM_COMMAND_QUEUED => with_state(|s| {
            while let Ok(cmd) = s.rx.try_recv() {
                s.on_command(cmd);
            }
        }),
        WM_HOTKEY | WM_TOGGLE => {
            if let Some(sink) = SINK.get() {
                sink(Event::Toggle);
            }
        }
        WM_TIMER if wparam == TIMER_PASTE => with_state(State::try_paste),
        WM_TIMER if wparam == TIMER_NOTIFY_DONE => {
            // SAFETY: our timer and notification icon.
            unsafe {
                KillTimer(hwnd, TIMER_NOTIFY_DONE);
                let data = NOTIFYICONDATAW {
                    cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: 1,
                    ..Default::default()
                };
                Shell_NotifyIconW(NIM_DELETE, &data);
            }
        }
        WM_NOTIFY_USER => {
            // SAFETY: the pointer was leaked by `notify` for this message.
            let (summary, body) = *unsafe { Box::from_raw(lparam as *mut (String, String)) };
            show_notification(hwnd, &summary, &body);
        }
        // SAFETY: default handling for everything else.
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    0
}

impl State {
    fn on_command(&mut self, cmd: Command) {
        // A new selection (including a copy without paste) supersedes a pending paste.
        if self.paste_deadline.take().is_some() {
            // SAFETY: our timer on our window.
            unsafe { KillTimer(hwnd(), TIMER_PASTE) };
        }
        let restore = matches!(cmd, Command::Restore { .. });
        match cmd {
            Command::Set { formats } | Command::Restore { formats } => {
                self.owned = false;
                if let Err(err) = self.set(&formats, restore) {
                    tracing::warn!("cannot set the clipboard: {err}");
                }
            }
            Command::Paste if !self.owned || TARGET.load(Ordering::Relaxed).is_null() => {}
            Command::Paste => {
                let delay =
                    std::env::var("COSMIC_CLIPBOARD_PASTE_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(160);
                self.paste_deadline = Some(Instant::now() + Duration::from_millis(u64::from(delay) + 500));
                // SAFETY: timer on our own window.
                unsafe { SetTimer(hwnd(), TIMER_PASTE, delay, None) };
            }
            Command::LocateCursor => {
                // SAFETY: remember the foreground window before the popup takes focus.
                let target = unsafe { GetForegroundWindow() };
                TARGET.store(target, Ordering::Relaxed);
                (self.sink)(Event::Cursor(locate(target, &self.caret)));
            }
        }
    }

    fn try_paste(&mut self) {
        // SAFETY: our timer and plain queries; neither requires opening the clipboard.
        unsafe {
            KillTimer(hwnd(), TIMER_PASTE);
            let Some(deadline) = self.paste_deadline.take() else { return };
            if !self.owned || GetClipboardOwner() != hwnd() || Instant::now() > deadline {
                return;
            }
            // Closing the popup and releasing Win+V can take longer than the delay.
            // Never send Ctrl+V to another application that gained focus meanwhile.
            let target = TARGET.load(Ordering::Relaxed);
            if GetForegroundWindow() == target
                && ![VK_LWIN, VK_RWIN, VK_MENU, VK_SHIFT, VK_CONTROL].into_iter().any(pressed)
            {
                paste(target);
            } else {
                self.paste_deadline = Some(deadline);
                SetTimer(hwnd(), TIMER_PASTE, 25, None);
            }
        }
    }

    fn on_update(&mut self) {
        // SAFETY: clipboard calls between Open/CloseClipboard on this thread.
        unsafe {
            if GetClipboardOwner() == hwnd() {
                return;
            }
            self.owned = false;
            if !open() {
                return;
            }
            let formats = self.read();
            CloseClipboard();
            let Some(formats) = formats else { return };
            if formats.is_empty() {
                return;
            }
            let sink = self.sink.clone();
            std::thread::spawn(move || {
                if let Some(ingested) = history::ingest(formats) {
                    sink(Event::Captured(Arc::new(ingested)));
                }
            });
        }
    }

    /// The interesting formats of the open clipboard; `None` for our own
    /// data and for content apps ask not to record.
    unsafe fn read(&self) -> Option<Vec<(String, Vec<u8>)>> {
        // SAFETY: the clipboard is open (caller).
        unsafe {
            if EnumClipboardFormats(0) == 0 {
                if !self.owned {
                    (self.sink)(Event::Cleared);
                }
                return None;
            }
            let available = |f: u32| IsClipboardFormatAvailable(f) != 0;
            if available(self.marker) || self.exclude.iter().any(|f| available(*f)) {
                return None;
            }
            if available(self.can_include) && !get(self.can_include).is_some_and(|d| can_record(&d)) {
                return None;
            }
            let mut out = Vec::new();
            if let Some(text) = get(CF_UNICODETEXT as u32) {
                let units: Vec<u16> = text.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
                let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
                out.push((
                    "text/plain;charset=utf-8".to_string(),
                    String::from_utf16_lossy(&units[..end]).into_bytes(),
                ));
            }
            if let Some(html) = get(self.html).and_then(|h| html_fragment(&h)) {
                out.push(("text/html".to_string(), html));
            }
            let drop = GetClipboardData(CF_HDROP as u32);
            if !drop.is_null() {
                let count = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
                let paths = (0..count).map(|i| {
                    let len = DragQueryFileW(drop, i, null_mut(), 0) as usize;
                    let mut buf = vec![0u16; len + 1];
                    DragQueryFileW(drop, i, buf.as_mut_ptr(), buf.len() as u32);
                    std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len]))
                });
                out.extend(uri_list(paths).map(|l| ("text/uri-list".to_string(), l)));
            }
            // Office can also offer a bitmap of the selected cells or text.
            // Keep the editable selection instead of classifying it as a picture.
            if out.iter().any(|(m, d)| m.starts_with("text/plain") && !d.is_empty())
                && let Some(rtf) = get(self.rtf)
            {
                out.push(("text/rtf".to_string(), rtf));
            } else if let Some(png) = get(self.png) {
                out.push(("image/png".to_string(), png));
            } else if let Some(bmp) = [CF_DIBV5, CF_DIB].into_iter().find_map(|f| dib_to_bmp(&get(f as u32)?)) {
                out.push(("image/bmp".to_string(), bmp));
            }
            Some(out)
        }
    }

    fn set(&mut self, formats: &Formats, restore: bool) -> Result<(), String> {
        let text = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING", "TEXT"]
            .into_iter()
            .find_map(|m| find(formats, m));
        let mut items: Vec<(u32, Vec<u8>)> = Vec::new();
        // Consumers enumerating formats should see rich data before plain text.
        if let Some(html) = find(formats, "text/html") {
            items.push((self.html, cf_html(&String::from_utf8_lossy(html))));
        }
        if let Some(rtf) = find(formats, "text/rtf") {
            items.push((self.rtf, rtf.to_vec()));
        }
        if let Some(uris) = find(formats, "text/uri-list") {
            let paths = uri_paths(uris);
            if !paths.is_empty() {
                items.push((CF_HDROP as u32, hdrop(&paths)));
                items.push((self.drop_effect, DROPEFFECT_COPY.to_le_bytes().to_vec()));
            }
        }
        if let Some((_, data)) = formats.iter().find(|(m, _)| m.starts_with("image/"))
            && let Ok(img) = image::load_from_memory(data)
        {
            if matches!(image::guess_format(data), Ok(image::ImageFormat::Png)) {
                items.push((self.png, data.as_ref().clone()));
            } else {
                let mut png = Vec::new();
                if img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).is_ok() {
                    items.push((self.png, png));
                }
            }
            let rgba = img.into_rgba8();
            let alpha = rgba.pixels().any(|p| p[3] != 255);
            let format = if alpha { CF_DIBV5 } else { CF_DIB };
            items.push((format as u32, rgba_to_dib(&rgba, alpha)));
        }
        if let Some(text) = text {
            let units = String::from_utf8_lossy(text);
            let bytes = units.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
            items.push((CF_UNICODETEXT as u32, bytes));
        }
        if items.is_empty() {
            return Err("no supported clipboard format".into());
        }
        items.push((self.marker, vec![1]));
        // SAFETY: clipboard calls between Open/CloseClipboard; ownership of
        // each global moves to the clipboard on success.
        unsafe {
            if !open() {
                return Err("the clipboard is busy".into());
            }
            // Recheck while the clipboard is locked, not when Cleared was queued.
            if restore && EnumClipboardFormats(0) != 0 {
                CloseClipboard();
                return Ok(());
            }
            if EmptyClipboard() == 0 {
                CloseClipboard();
                return Err("cannot clear the clipboard".into());
            }
            for (format, data) in items {
                let mem = GlobalAlloc(GMEM_MOVEABLE, data.len().max(1));
                if mem.is_null() {
                    continue;
                }
                let ptr = GlobalLock(mem) as *mut u8;
                if ptr.is_null() {
                    GlobalFree(mem);
                    continue;
                }
                std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
                GlobalUnlock(mem);
                if SetClipboardData(format, mem).is_null() {
                    GlobalFree(mem);
                } else if format != self.marker && format != self.drop_effect {
                    self.owned = true;
                }
            }
            CloseClipboard();
        }
        if self.owned { Ok(()) } else { Err("no clipboard format could be written".into()) }
    }
}

/// Opens the clipboard, retrying while another app holds it.
unsafe fn open() -> bool {
    for _ in 0..20 {
        // SAFETY: our own window.
        if unsafe { OpenClipboard(hwnd()) } != 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// Copies the data of a clipboard format (clipboard must be open).
unsafe fn get(format: u32) -> Option<Vec<u8>> {
    // SAFETY: the handle comes from the open clipboard and is only read.
    unsafe {
        let mem = GetClipboardData(format);
        if mem.is_null() {
            return None;
        }
        let size = GlobalSize(mem);
        if size == 0 || size > MAX_FORMAT_BYTES {
            return None;
        }
        let ptr = GlobalLock(mem) as *const u8;
        if ptr.is_null() {
            return None;
        }
        let data = std::slice::from_raw_parts(ptr, size).to_vec();
        GlobalUnlock(mem);
        Some(data)
    }
}

/// CanIncludeInClipboardHistory is a DWORD, not the entire (possibly padded)
/// global allocation. An unreadable opt-out must not expose private content.
fn can_record(data: &[u8]) -> bool {
    data.starts_with(&1u32.to_le_bytes())
}

/// The fragment of a CF_HTML ("HTML Format") payload.
fn html_fragment(data: &[u8]) -> Option<Vec<u8>> {
    let header = String::from_utf8_lossy(&data[..data.len().min(512)]);
    let offset = |key: &str| -> Option<usize> {
        let rest = header.split_once(key)?.1;
        rest.trim_start_matches(':').lines().next()?.trim().parse().ok()
    };
    let (start, end) = (offset("StartFragment")?, offset("EndFragment")?);
    let fragment = data.get(start..end.min(data.len()))?;
    (!fragment.is_empty()).then(|| fragment.to_vec())
}

/// Wraps HTML into CF_HTML with its byte offset header.
fn cf_html(html: &str) -> Vec<u8> {
    let (before, fragment, after) = match (html.find("<!--StartFragment-->"), html.find("<!--EndFragment-->")) {
        (Some(s), Some(e)) if s < e => {
            let s = s + "<!--StartFragment-->".len();
            (html[..s].to_string(), &html[s..e], html[e..].to_string())
        }
        _ => ("<html><body><!--StartFragment-->".to_string(), html, "<!--EndFragment--></body></html>".to_string()),
    };
    let header_len = "Version:0.9\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n".len();
    let start_fragment = header_len + before.len();
    let end_fragment = start_fragment + fragment.len();
    let end_html = end_fragment + after.len();
    format!(
        "Version:0.9\r\nStartHTML:{header_len:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n{before}{fragment}{after}\0"
    )
    .into_bytes()
}

/// A CF_HDROP payload: `DROPFILES` and the NUL-separated wide paths.
fn hdrop(paths: &[std::path::PathBuf]) -> Vec<u8> {
    let header = DROPFILES { pFiles: size_of::<DROPFILES>() as u32, fWide: 1, ..Default::default() };
    // SAFETY: DROPFILES is plain old data.
    let mut out =
        unsafe { std::slice::from_raw_parts(&header as *const _ as *const u8, size_of::<DROPFILES>()) }.to_vec();
    for path in paths {
        out.extend(path.display().to_string().encode_utf16().chain([0]).flat_map(|u| u.to_le_bytes()));
    }
    out.extend([0, 0]);
    out
}

/// A BMP file for a packed DIB (`BITMAPINFOHEADER` or a later version).
fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    let u32_at = |i: usize| Some(u32::from_le_bytes(dib.get(i..i + 4)?.try_into().ok()?));
    let u16_at = |i: usize| Some(u16::from_le_bytes(dib.get(i..i + 2)?.try_into().ok()?));
    let header = u32_at(0)? as usize;
    let bits = u16_at(14)?;
    let compression = u32_at(16)?;
    let used = u32_at(32)? as usize;
    let masks = if header == 40 && compression == 3 { 12 } else { 0 };
    let colors = if bits <= 8 && used == 0 { 1usize << bits } else { used };
    let palette = colors * 4;
    let offset = 14 + header + masks + palette;
    if header < 40 || offset >= 14 + dib.len() {
        return None;
    }
    let mut out = Vec::with_capacity(14 + dib.len());
    out.extend(b"BM");
    out.extend(((14 + dib.len()) as u32).to_le_bytes());
    out.extend([0u8; 4]);
    out.extend((offset as u32).to_le_bytes());
    out.extend(dib);
    Some(out)
}

/// BI_RGB ignores the fourth byte. Use explicit V5 masks for transparent
/// pictures; Windows also synthesizes CF_DIB for older consumers.
fn rgba_to_dib(img: &image::RgbaImage, alpha: bool) -> Vec<u8> {
    let (w, h) = img.dimensions();
    let header = if alpha { 124u32 } else { 40u32 };
    let mut out = Vec::with_capacity(header as usize + img.as_raw().len());
    out.extend(header.to_le_bytes());
    out.extend((w as i32).to_le_bytes());
    out.extend((h as i32).to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(32u16.to_le_bytes());
    out.extend(if alpha { BI_BITFIELDS } else { 0 }.to_le_bytes());
    out.extend((w * h * 4).to_le_bytes());
    out.extend([0u8; 16]);
    if alpha {
        for mask in [0x00ff0000u32, 0x0000ff00, 0x000000ff, 0xff000000] {
            out.extend(mask.to_le_bytes());
        }
        out.extend(0x73524742u32.to_le_bytes()); // LCS_sRGB
        out.resize(108, 0);
        out.extend(LCS_GM_IMAGES.to_le_bytes());
        out.resize(header as usize, 0);
    }
    for row in img.rows().rev() {
        for p in row {
            out.extend([p[2], p[1], p[0], p[3]]);
        }
    }
    out
}

fn key(vk: u16, up: bool) -> INPUT {
    let mut flags = if up { KEYEVENTF_KEYUP } else { 0 };
    if vk == VK_INSERT {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

fn send(keys: &[INPUT]) {
    // SAFETY: a valid array of keyboard inputs.
    unsafe { SendInput(keys.len() as u32, keys.as_ptr(), size_of::<INPUT>() as i32) };
}

fn window_class(target: HWND) -> String {
    let mut class = [0u16; 128];
    // SAFETY: GetClassNameW writes at most the provided buffer length.
    let len = unsafe { GetClassNameW(target, class.as_mut_ptr(), class.len() as i32) };
    String::from_utf16_lossy(&class[..len as usize])
}

fn paste(target: HWND) {
    let keys = paste_keys(&window_class(target));
    // SAFETY: plain foreground query, immediately before sending the chord.
    if unsafe { GetForegroundWindow() } == target {
        send(&keys);
    }
}

fn paste_keys(class: &str) -> Vec<INPUT> {
    // CMD and PowerShell can both be hosted by Terminal or classic conhost.
    // The host, not the shell or its window title, handles the shortcut.
    let chord: &[u16] = match class {
        "CASCADIA_HOSTING_WINDOW_CLASS" => &[VK_CONTROL, VK_SHIFT, VK_V],
        "ConsoleWindowClass" | "mintty" | "PuTTY" => &[VK_SHIFT, VK_INSERT],
        _ => &[VK_CONTROL, VK_V],
    };
    let down = chord.iter().map(|&vk| key(vk, false));
    let up = chord.iter().rev().map(|&vk| key(vk, true));
    down.chain(up).collect()
}

fn rect(r: &RECT) -> (f32, f32, f32, f32) {
    (r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32)
}

/// Prefer a native caret, then UI Automation, then the pointer. An editor
/// can leave a hidden one-pixel caret at the origin for IME compatibility.
fn locate(target: HWND, probe: &caret::Probe) -> Option<CursorPos> {
    // SAFETY: plain queries with properly sized out structs.
    unsafe {
        let mut gui = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        let thread = GetWindowThreadProcessId(target, null_mut());
        let mut window = RECT::default();
        let valid_window = GetWindowRect(target, &mut window) != 0;
        let visible = |r: &RECT| {
            valid_window
                && r.bottom.saturating_sub(r.top) > 1
                && (window.left..window.right).contains(&r.left)
                && r.top < window.bottom
                && r.bottom > window.top
        };
        let caret = (GetGUIThreadInfo(thread, &mut gui) != 0 && !gui.hwndCaret.is_null())
            .then(|| {
                let mut top = POINT { x: gui.rcCaret.left, y: gui.rcCaret.top };
                let mut bottom = POINT { x: gui.rcCaret.left, y: gui.rcCaret.bottom };
                (ClientToScreen(gui.hwndCaret, &mut top) != 0 && ClientToScreen(gui.hwndCaret, &mut bottom) != 0)
                    .then_some(RECT { left: top.x, top: top.y, right: bottom.x, bottom: bottom.y })
            })
            .flatten()
            .filter(visible)
            .or_else(|| probe.locate(window_class(target).starts_with("Chrome_WidgetWin_")).filter(visible))
            .filter(|_| GetForegroundWindow() == target);
        let mut pointer = POINT::default();
        if GetCursorPos(&mut pointer) == 0 && caret.is_none() {
            return None;
        }
        let anchor = caret.map_or(pointer, |r| POINT { x: r.left, y: r.top });
        let monitor = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
        let (mut dpi_x, mut dpi_y) = (96, 96);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let scale = dpi_x.max(48) as f32 / 96.0;
        let (x, y, width, height) = rect(&info.rcWork);
        let screen = Some(Screen { x, y, width, height, scale });
        Some(match caret {
            Some(r) => CursorPos {
                output: None,
                x: r.left as f32,
                y: r.bottom as f32 + 4.0 * scale,
                above: Some(r.top as f32 - 16.0 * scale),
                screen,
            },
            None => CursorPos { output: None, x: pointer.x as f32, y: pointer.y as f32, above: None, screen },
        })
    }
}

thread_local! {
    static V_SWALLOWED: Cell<bool> = const { Cell::new(false) };
}

#[derive(Debug, PartialEq, Eq)]
enum HotkeyAction {
    Pass,
    Suppress,
    Toggle,
}

fn win_v(swallowed: &Cell<bool>, vk: u16, down: bool, pressed: impl Fn(u16) -> bool) -> HotkeyAction {
    match vk {
        // When focus changes we may see neither key-up. A fresh Win-down
        // starts a new chord, not another repeat of the last Win+V.
        VK_LWIN | VK_RWIN => swallowed.set(false),
        VK_V if !down && swallowed.replace(false) => return HotkeyAction::Suppress,
        VK_V if down && (pressed(VK_LWIN) || pressed(VK_RWIN)) => {
            if swallowed.get() {
                return HotkeyAction::Suppress;
            }
            if !pressed(VK_CONTROL) && !pressed(VK_MENU) && !pressed(VK_SHIFT) {
                swallowed.set(true);
                return HotkeyAction::Toggle;
            }
        }
        _ => {}
    }
    HotkeyAction::Pass
}

/// Win+V: a hotkey if Explorer doesn't own it (clipboard history off),
/// else a low-level keyboard hook that takes the keys first.
fn register_hotkey(hwnd: HWND) {
    // SAFETY: our own window.
    if unsafe { RegisterHotKey(hwnd, 1, MOD_WIN | MOD_NOREPEAT, VK_V as u32) } != 0 {
        return;
    }
    // Windows silently removes a slow low-level hook. Never share its message
    // loop with clipboard owners rendering data on demand or PNG conversion.
    if let Err(err) = std::thread::Builder::new().name("windows-hotkey".into()).spawn(|| {
        // SAFETY: the hook lives on this thread for the lifetime of the process.
        let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), GetModuleHandleW(null()), 0) };
        if hook.is_null() {
            tracing::warn!("cannot register Win+V: {}", std::io::Error::last_os_error());
            return;
        }
        message_loop();
    }) {
        tracing::warn!("cannot start Win+V listener: {err}");
    }
}

fn pressed(vk: u16) -> bool {
    // SAFETY: plain query.
    unsafe { GetAsyncKeyState(vk as i32) < 0 }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        // SAFETY: for WH_KEYBOARD_LL, lparam points to a KBDLLHOOKSTRUCT.
        let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        let vk = info.vkCode as u16;
        if info.flags & LLKHF_INJECTED == 0 {
            match V_SWALLOWED.with(|state| win_v(state, vk, down, pressed)) {
                HotkeyAction::Pass => {}
                HotkeyAction::Suppress => return 1,
                HotkeyAction::Toggle => {
                    // Mask Start before either key can be released.
                    send(&[key(VK_DUMMY, false), key(VK_DUMMY, true)]);
                    // SAFETY: posting to our own window.
                    unsafe { PostMessageW(hwnd(), WM_TOGGLE, 0, 0) };
                    return 1;
                }
            }
        }
    }
    // SAFETY: passing the event on.
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

/// Shows a notification (a balloon, shown as a toast on Windows 10/11).
pub fn notify(summary: &str, body: &str) {
    let hwnd = hwnd();
    if hwnd.is_null() {
        return;
    }
    let data = Box::into_raw(Box::new((summary.to_string(), body.to_string())));
    // SAFETY: the message handler takes the box back.
    if unsafe { PostMessageW(hwnd, WM_NOTIFY_USER, 0, data as LPARAM) } == 0 {
        // SAFETY: not posted, so still ours.
        drop(unsafe { Box::from_raw(data) });
    }
}

fn copy_wide<const N: usize>(dst: &mut [u16; N], s: &str) {
    for (d, c) in dst.iter_mut().zip(s.encode_utf16().take(N - 1)) {
        *d = c;
    }
}

fn show_notification(hwnd: HWND, summary: &str, body: &str) {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_INFO | NIF_ICON | NIF_TIP,
        dwInfoFlags: NIIF_INFO,
        ..Default::default()
    };
    // SAFETY: plain Win32 calls with a fully initialised struct.
    unsafe {
        let instance = GetModuleHandleW(null());
        // The exe's icon (resource 1), else the generic application icon.
        data.hIcon = LoadIconW(instance, 1 as _);
        if data.hIcon.is_null() {
            data.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
        }
        copy_wide(&mut data.szTip, "Clipstack");
        copy_wide(&mut data.szInfoTitle, summary);
        copy_wide(&mut data.szInfo, if body.is_empty() { " " } else { body });
        Shell_NotifyIconW(NIM_DELETE, &data);
        Shell_NotifyIconW(NIM_ADD, &data);
        SetTimer(hwnd, TIMER_NOTIFY_DONE, 15_000, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_uses_the_console_host_and_releases_modifiers_in_reverse_order() {
        let events = |class| {
            paste_keys(class)
                .into_iter()
                .map(|input| {
                    // SAFETY: paste_keys only constructs keyboard events.
                    let k = unsafe { input.Anonymous.ki };
                    (k.wVk, k.dwFlags)
                })
                .collect::<Vec<_>>()
        };
        let up = KEYEVENTF_KEYUP;
        let ext = KEYEVENTF_EXTENDEDKEY;
        assert_eq!(
            events("CASCADIA_HOSTING_WINDOW_CLASS"),
            [(VK_CONTROL, 0), (VK_SHIFT, 0), (VK_V, 0), (VK_V, up), (VK_SHIFT, up), (VK_CONTROL, up)]
        );
        assert_eq!(
            events("ConsoleWindowClass"),
            [(VK_SHIFT, 0), (VK_INSERT, ext), (VK_INSERT, ext | up), (VK_SHIFT, up)]
        );
        assert_eq!(events("Chrome_WidgetWin_1"), [(VK_CONTROL, 0), (VK_V, 0), (VK_V, up), (VK_CONTROL, up)]);
    }

    #[test]
    fn win_v_ignores_repeats_but_recovers_without_v_up() {
        use HotkeyAction::{Pass, Suppress, Toggle};

        let state = Cell::new(false);
        for win in [VK_LWIN, VK_RWIN] {
            let held = |vk| vk == win;
            assert_eq!(win_v(&state, VK_V, true, held), Toggle);
            assert_eq!(win_v(&state, VK_V, true, held), Suppress);
            assert_eq!(win_v(&state, win, true, |_| false), Pass);
            assert_eq!(win_v(&state, VK_V, true, held), Toggle);
            assert_eq!(win_v(&state, win, false, held), Pass);
            assert_eq!(win_v(&state, VK_V, true, |_| false), Pass);
            assert_eq!(win_v(&state, VK_V, true, |vk| held(vk) || vk == VK_CONTROL), Pass);
            assert_eq!(win_v(&state, VK_V, true, held), Toggle);
            assert_eq!(win_v(&state, VK_V, false, held), Suppress);
        }
    }

    #[test]
    fn cf_html_round_trip() {
        let data = cf_html("<b>Hi</b>");
        assert_eq!(html_fragment(&data).as_deref(), Some(&b"<b>Hi</b>"[..]));
    }

    #[test]
    fn cf_html_offsets_count_bytes_with_explicit_markers() {
        let data = cf_html("<p>\u{e9}<!--StartFragment-->\u{1f34e}<!--EndFragment--></p>");
        assert_eq!(html_fragment(&data).unwrap(), "\u{1f34e}".as_bytes());
    }

    #[test]
    fn dib_round_trip_preserves_row_order_and_channels() {
        let image = image::RgbaImage::from_raw(1, 2, vec![255, 1, 2, 255, 3, 4, 255, 255]).unwrap();
        let bmp = dib_to_bmp(&rgba_to_dib(&image, false)).unwrap();
        assert_eq!(image::load_from_memory(&bmp).unwrap().to_rgba8(), image);
    }

    #[test]
    fn dibv5_preserves_transparency_without_png() {
        let image = image::RgbaImage::from_raw(2, 1, vec![255, 1, 2, 0, 3, 4, 255, 128]).unwrap();
        let bmp = dib_to_bmp(&rgba_to_dib(&image, true)).unwrap();
        assert_eq!(image::load_from_memory(&bmp).unwrap().to_rgba8(), image);
        assert!(dib_to_bmp(&bmp[14..90]).is_none());
    }

    #[test]
    fn history_flag_ignores_allocator_padding_and_fails_closed() {
        assert!(!can_record(&[0, 0, 0, 0, 255]));
        assert!(!can_record(&[1]));
        assert!(can_record(&[1, 0, 0, 0, 255]));
    }
}
