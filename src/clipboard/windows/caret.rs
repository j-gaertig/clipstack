//! UI Automation fallback for editors that draw their own caret. Only query
//! geometry, never text. A slow provider must not hold up Win+V.

use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

use windows::Win32::{
    System::{
        Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize},
        Ole::{SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetElemsize, SafeArrayGetLBound},
    },
    UI::Accessibility::{
        CUIAutomation8, IUIAutomation2, IUIAutomationTextPattern, IUIAutomationTextPattern2, IUIAutomationTextRange,
        TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, TextUnit_Character, UIA_TextPattern2Id,
        UIA_TextPatternId,
    },
};
use windows_sys::Win32::Foundation::RECT;

type Reply = mpsc::SyncSender<Option<RECT>>;

pub struct Probe(mpsc::SyncSender<Reply>);

impl Probe {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::sync_channel::<Reply>(1);
        let _ = std::thread::Builder::new().name("windows-caret".into()).spawn(move || {
            // SAFETY: UIA runs on its own MTA thread. All COM objects are
            // created, used and dropped there before CoUninitialize.
            unsafe {
                if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                    return;
                }
                let client: windows::core::Result<IUIAutomation2> =
                    CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER);
                if let Ok(client) = client {
                    let _ = client.SetConnectionTimeout(80);
                    let _ = client.SetTransactionTimeout(80);
                    for reply in rx {
                        let _ = reply.send(caret_range(&client).and_then(bounds));
                    }
                }
                CoUninitialize();
            }
        });
        Self(tx)
    }

    pub fn locate(&self, chromium: bool) -> Option<RECT> {
        // Chromium builds its accessibility tree on the first UIA request.
        // Retry once within the same deadline, never wait for a busy worker.
        let deadline = Instant::now() + Duration::from_millis(120);
        let query = || {
            let (tx, rx) = mpsc::sync_channel(1);
            self.0.try_send(tx).ok()?;
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok()
        };
        let result = query()?;
        let pause = Duration::from_millis(40);
        if chromium && result.is_none() && Instant::now() + pause < deadline {
            std::thread::sleep(pause);
            return query()?;
        }
        result
    }
}

fn caret_range(client: &IUIAutomation2) -> Option<IUIAutomationTextRange> {
    // SAFETY: local COM references on the probe thread.
    unsafe {
        let element = client.GetFocusedElement().ok()?;
        if element.CurrentIsPassword().ok()?.as_bool() {
            return None;
        }
        let mut active = Default::default();
        if let Ok(pattern) = element.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id)
            && let Ok(range) = pattern.GetCaretRange(&mut active)
        {
            return active.as_bool().then_some(range);
        }
        // Older providers expose a collapsed selection instead of TextPattern2.
        let pattern = element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId).ok()?;
        let ranges = pattern.GetSelection().ok()?;
        if ranges.Length().ok()? != 1 {
            return None;
        }
        let range = ranges.GetElement(0).ok()?;
        let length =
            range.CompareEndpoints(TextPatternRangeEndpoint_Start, &range, TextPatternRangeEndpoint_End).ok()?;
        (length == 0).then_some(range)
    }
}

fn bounds(range: IUIAutomationTextRange) -> Option<RECT> {
    if let Some(rect) = rectangle(&range) {
        return Some(rect);
    }
    // Some providers return no rectangle for an empty range. Expand only
    // the local range, not the selection in the editor.
    // SAFETY: the range belongs to this thread.
    unsafe { range.ExpandToEnclosingUnit(TextUnit_Character).ok()? };
    rectangle(&range)
}

fn rectangle(range: &IUIAutomationTextRange) -> Option<RECT> {
    // SAFETY: UIA returns an owned SAFEARRAY of doubles in screen pixels.
    // Check the layout before copying and release it even for an empty range.
    unsafe {
        let array = range.GetBoundingRectangles().ok()?;
        if array.is_null() {
            return None;
        }
        let rect = (|| {
            if SafeArrayGetDim(array) != 1 || SafeArrayGetElemsize(array) as usize != size_of::<f64>() {
                return None;
            }
            let first = SafeArrayGetLBound(array, 1).ok()?;
            let mut values = [0.0f64; 4];
            for (i, value) in values.iter_mut().enumerate() {
                let index = first.checked_add(i as i32)?;
                SafeArrayGetElement(array, &index, std::ptr::from_mut(value).cast()).ok()?;
            }
            let [x, y, width, height] = values;
            if !values.iter().all(|v| v.is_finite()) || height <= 0.0 {
                return None;
            }
            Some(RECT {
                left: x.round() as i32,
                top: y.round() as i32,
                right: (x + width).round() as i32,
                bottom: (y + height).round() as i32,
            })
        })();
        let _ = SafeArrayDestroy(array);
        rect
    }
}
