//! Another program that uses the shell's windows from outside: through Windows UI Automation (AC213-4) and through
//! Argus (AC213-6). Its own windows lie in front of them and must stay as they are.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::Duration;

use base64::Engine;
use kumihimo_ui::geom::Rect;
use serde_json::{json, Value};
use windows::core::{BSTR, Result};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern, IUIAutomationValuePattern,
    TreeScope_Descendants, UIA_AutomationIdPropertyId, UIA_ButtonControlTypeId, UIA_EditControlTypeId, UIA_InvokePatternId,
    UIA_ValuePatternId,
};
use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DispatchMessageW, GetClientRect, GetClassNameW, GetTopWindow, GetWindow, IsWindowVisible,
    PeekMessageW, SetForegroundWindow, GW_HWNDNEXT, MSG, PM_REMOVE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use crate::page::{BUTTON, FIELD, FIELD_AT, FIELD_SIZE};
use crate::picture::Picture;
use crate::shell::{find, wait, PANE, ROOT};
use crate::{check, setting, wide};

type Window = windows_sys::Win32::Foundation::HWND;

/// What the gate's and the witnesses' windows are like: which is active and has the keyboard, and their order. A hidden
/// desktop has no foreground window; the active window of the witnesses' thread stands for it.
#[derive(Debug, PartialEq)]
struct Desk {
    front: isize,
    focus: isize,
    order: Vec<isize>,
    /// Visible windows that come and go by themselves, by class.
    others: Vec<String>,
}

fn witnesses() -> Vec<isize> {
    (0..2)
        .map(|at| {
            // SAFETY: a window of a system class and of this thread.
            unsafe {
                let made = CreateWindowExW(
                    0, wide("EDIT").as_ptr(), wide("gate witness").as_ptr(), WS_OVERLAPPEDWINDOW | WS_VISIBLE, at * 30,
                    at * 30, 1000, 800, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null(),
                );
                SetForegroundWindow(made);
                made as isize
            }
        })
        .collect()
}

fn desk(own: &[isize]) -> Desk {
    // SAFETY: plain questions, and the messages of this thread's own windows.
    unsafe {
        let mut message: MSG = std::mem::zeroed();
        while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            DispatchMessageW(&message);
        }
        let (mut order, mut others, mut next) = (Vec::new(), Vec::new(), GetTopWindow(std::ptr::null_mut()));
        let gate = [find(ROOT) as isize, find(PANE) as isize];
        while !next.is_null() {
            if own.contains(&(next as isize)) || gate.contains(&(next as isize)) {
                order.push(next as isize);
            } else if IsWindowVisible(next) != 0 {
                let mut name = [0u16; 64];
                let length = GetClassNameW(next, name.as_mut_ptr(), 64);
                others.push(String::from_utf16_lossy(&name[..length as usize]));
            }
            next = GetWindow(next, GW_HWNDNEXT);
        }
        Desk { front: GetActiveWindow() as isize, focus: GetFocus() as isize, order, others }
    }
}

/// Where a logical rectangle of a window is on the screen.
fn on_screen(window: Window, rect: Rect) -> [i32; 4] {
    let mut origin = POINT { x: 0, y: 0 };
    // SAFETY: a window handle and a point that outlives the call.
    let scale = unsafe {
        ClientToScreen(window, &mut origin);
        windows_sys::Win32::UI::HiDpi::GetDpiForWindow(window) as f32 / 96.0
    };
    let edge = |from: i32, at: f32| from + (at * scale).round() as i32;
    [edge(origin.x, rect.x0), edge(origin.y, rect.y0), edge(origin.x, rect.x1), edge(origin.y, rect.y1)]
}

fn close(a: [i32; 4], b: [i32; 4]) -> bool {
    a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 1)
}

struct Reader(IUIAutomation);

struct Seen {
    name: String,
    role: i32,
    place: [i32; 4],
    focused: bool,
}

impl Reader {
    fn new() -> Result<Self> {
        // SAFETY: this thread's COM, for as long as the process lives.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            Ok(Self(CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?))
        }
    }

    fn find(&self, window: Window, id: &str) -> Result<IUIAutomationElement> {
        // SAFETY: interfaces of this thread.
        unsafe {
            let root = self.0.ElementFromHandle(HWND(window))?;
            let wanted = self.0.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(BSTR::from(id)))?;
            root.FindFirst(TreeScope_Descendants, &wanted)
        }
    }

    fn see(&self, window: Window, id: &str) -> Result<Seen> {
        let found = self.find(window, id)?;
        // SAFETY: as above.
        unsafe {
            let at = found.CurrentBoundingRectangle()?;
            Ok(Seen {
                name: found.CurrentName()?.to_string(),
                role: found.CurrentControlType()?.0,
                place: [at.left, at.top, at.right, at.bottom],
                focused: found.CurrentHasKeyboardFocus()?.as_bool(),
            })
        }
    }

    fn value(&self, window: Window) -> Result<IUIAutomationValuePattern> {
        // SAFETY: as above.
        unsafe { self.find(window, FIELD)?.GetCurrentPatternAs(UIA_ValuePatternId) }
    }

    fn text(&self, window: Window) -> String {
        // SAFETY: as above.
        self.value(window).and_then(|value| unsafe { value.CurrentValue() }).map_or_else(|e| e.to_string(), |v| v.to_string())
    }
}

fn automation(window: Window, title: &str) -> Result<()> {
    let reader = Reader::new()?;
    let (button, field) = (reader.see(window, BUTTON)?, reader.see(window, FIELD)?);
    let names = button.name == "Pressed 0 times, not typing" && field.name == "Name";
    check(4, names, &format!("{title}: names"), format!("{:?} {:?}", button.name, field.name));
    let roles = button.role == UIA_ButtonControlTypeId.0 && field.role == UIA_EditControlTypeId.0;
    check(4, roles, &format!("{title}: roles"), format!("{} {}", button.role, field.role));
    let wanted = on_screen(window, Rect::xywh(FIELD_AT.x, FIELD_AT.y, FIELD_SIZE.0, FIELD_SIZE.1));
    check(4, close(field.place, wanted), &format!("{title}: bounds"), format!("{:?}, drawn at {wanted:?}", field.place));
    check(4, reader.text(window) == "Ada", &format!("{title}: value"), reader.text(window));
    // SAFETY: as above.
    unsafe {
        let press: IUIAutomationInvokePattern = reader.find(window, BUTTON)?.GetCurrentPatternAs(UIA_InvokePatternId)?;
        press.Invoke()?;
        let pressed = || reader.see(window, BUTTON).map_or_else(|e| e.to_string(), |seen| seen.name);
        check(4, wait(Duration::from_secs(5), || pressed().starts_with("Pressed 1 ")), &format!("{title}: the button is pressed"), pressed());
        reader.value(window)?.SetValue(&BSTR::from("Grace 日本"))?;
        check(4, wait(Duration::from_secs(5), || reader.text(window) == "Grace 日本"), &format!("{title}: the field is set"), reader.text(window));
        // The window has not the keyboard, and does not get it for this.
        reader.find(window, FIELD)?.SetFocus()?;
        let moved = wait(Duration::from_secs(5), || pressed().ends_with(", typing"));
        let focused = reader.see(window, FIELD)?.focused;
        check(4, moved && !focused, &format!("{title}: the focus moves inside a window that is not active"), format!("{} {focused}", pressed()));
    }
    Ok(())
}

struct Model {
    address: String,
    token: String,
}

impl Model {
    fn ask(&self, method: &str, params: Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": method, "params": params, "session_token": self.token,
            "client_session_id": "gate", "agent_label": "gate",
        });
        let mut stream = TcpStream::connect(&self.address).expect("the steering connection");
        stream.set_read_timeout(Some(Duration::from_secs(20))).expect("a time limit");
        stream.write_all(format!("{request}\n").as_bytes()).expect("a request");
        let mut answer = String::new();
        BufReader::new(stream).read_line(&mut answer).expect("an answer");
        serde_json::from_str(&answer).expect("one line of JSON")
    }

    /// `method` on the window as it is now; asked again when it moved on in between.
    fn on(&self, window: &str, method: &str, mut params: Value) -> Value {
        for _ in 0..20 {
            let all = self.ask("argus.list_windows", json!({}));
            let listed = all["result"]["windows"].as_array().cloned().unwrap_or_default();
            params["window_id"] = json!(window);
            params["expected_revision"] =
                listed.iter().find(|w| w["window_id"] == window).map_or(Value::Null, |w| w["revision"].clone());
            let answer = self.ask(method, params.clone());
            if !answer.to_string().contains("stale") {
                return answer;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        json!({"error": "the window never held still"})
    }

    fn picture(&self, window: &str, name: &str) -> std::result::Result<Picture, String> {
        let answer = self.on(window, "argus.screenshot", json!({}));
        let text = answer["result"]["png_base64"].as_str().ok_or_else(|| shown(&answer))?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(text).map_err(|error| error.to_string())?;
        let picture = Picture::decode(&bytes)?;
        picture.save(name);
        Ok(picture)
    }
}

fn shown(answer: &Value) -> String {
    answer.to_string().chars().take(600).collect()
}

fn node<'a>(tree: &'a Value, author: &str) -> Option<&'a Value> {
    if tree["author_id"] == author {
        return Some(tree);
    }
    tree["children"].as_array()?.iter().find_map(|child| node(child, author))
}

fn argus(model: &Model, id: &str, window: Window) {
    let look = || model.on(id, "argus.inspect", json!({}));
    let seen = look();
    let tree = &seen["result"]["snapshot"];
    let (button, field) = (node(&tree["root"], BUTTON), node(&tree["root"], FIELD));
    let live = tree["viewport"]["source"] == "live_window" && button.is_some() && field.is_some();
    check(6, live, &format!("{id}: inspect gives the live tree"), if live { tree["viewport"].to_string() } else { shown(&seen) });
    let bounds = field.map_or(Value::Null, |field| field["bounds"].clone());
    let near = |name: &str, wanted: f32| bounds[name].as_f64().is_some_and(|got| (got - f64::from(wanted)).abs() < 1.0);
    let good = near("x", FIELD_AT.x) && near("y", FIELD_AT.y) && near("w", FIELD_SIZE.0) && near("h", FIELD_SIZE.1);
    check(6, good, &format!("{id}: with the bounds"), &bounds);

    let before = model.picture(id, &format!("argus-{id}-before"));
    let click = model.on(id, "argus.click", json!({"target": BUTTON}));
    let set = model.on(id, "argus.set_value", json!({"target": FIELD, "value": "Ada Lovelace"}));
    let receipts = click["result"].is_object() && set["result"].is_object();
    check(6, receipts, &format!("{id}: click and set_value give receipts"), format!("{} {}", shown(&click), shown(&set)));
    let done = wait(Duration::from_secs(5), || {
        let tree = look();
        let root = &tree["result"]["snapshot"]["root"];
        node(root, BUTTON).is_some_and(|b| b["label"].as_str().is_some_and(|l| l.starts_with("Pressed 2 ")))
            && node(root, FIELD).is_some_and(|f| f["value"] == "Ada Lovelace")
    });
    check(6, done, &format!("{id}: and their effect is there"), if done { String::new() } else { shown(&look()) });
    let after = model.picture(id, &format!("argus-{id}-after"));

    // The picture is the window's own frame: other windows lie over it, and only the button and the field changed.
    let mut area = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    // SAFETY: a window handle and a rectangle that outlives the call.
    let scale = unsafe {
        GetClientRect(window, &mut area);
        windows_sys::Win32::UI::HiDpi::GetDpiForWindow(window) as f32 / 96.0
    };
    match (before, after) {
        (Ok(before), Ok(after)) => {
            let size = (after.width as i32, after.height as i32) == (area.right, area.bottom);
            let (inside, outside) = after.changes(&before, Rect::xywh(15.0, 43.0, FIELD_SIZE.0 + 2.0, 70.0), scale);
            let ground = after.count(crate::picture::first(crate::page::ground()));
            let good = size && inside > 50 && outside == 0 && ground > 1000;
            let numbers = format!("{}x{}, {inside} pixels changed at the controls, {outside} elsewhere", after.width, after.height);
            check(6, good, &format!("{id}: the picture is the frame drawn, under two other windows"), numbers);
        }
        (before, after) => check(6, false, &format!("{id}: a picture"), format!("{:?} {:?}", before.err(), after.err())),
    }
}

pub fn run() {
    // SAFETY: before the first window of this process.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let own = witnesses();
    std::thread::sleep(Duration::from_millis(300));
    let before = desk(&own);
    let ready = before.order.len() == 4 && Some(&before.front) == own.last();
    check(4, ready, "another window is in front before the test", format!("{before:?}"));
    let model = Model { address: setting("HSK_ADDRESS"), token: setting("HSK_TOKEN") };
    for (title, id) in [(ROOT, "main"), (PANE, "detached-1")] {
        let window = find(title);
        if let Err(error) = automation(window, id) {
            check(4, false, &format!("{id}: read and used from another process"), error);
        }
        argus(&model, id, window);
    }
    let after = desk(&own);
    check(4, (before.front, before.focus, &before.order) == (after.front, after.focus, &after.order), "the window in front, the keyboard and the order of the windows are as before", format!("{after:?}"));
}
