//! What the shell shows in the checks, and an assistive tool that reads it through Windows UI Automation.

use std::sync::{Arc, Mutex};

use handshake_shell::ArgusContent;
use handshake_shell_accessibility::accesskit::{Action, Node, Rect, Role};
use handshake_shell_accessibility::{text_run, AccessRequest, NodeKey, SemanticFrame, SemanticNode};
use windows::core::BSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern, IUIAutomationTextPattern,
    TreeScope_Descendants, UIA_AutomationIdPropertyId, UIA_InvokePatternId, UIA_TextPatternId,
};

pub const BUTTON: &str = "check.button";
pub const FIELD: &str = "check.field";

/// The requests that reached the owner of the content.
pub type Requests = Arc<Mutex<Vec<(String, String)>>>;

pub struct Screen(pub Requests);

impl ArgusContent for Screen {
    fn frame(&mut self, id: &str) -> SemanticFrame {
        let mut button = Node::new(Role::Button);
        button.set_label(format!("Button of {id}"));
        button.set_author_id(BUTTON);
        button.set_bounds(Rect::new(10.0, 10.0, 90.0, 40.0));
        button.add_action(Action::Click);
        let mut field = Node::new(Role::TextInput);
        field.set_label("Name");
        field.set_author_id(FIELD);
        field.set_bounds(Rect::new(10.0, 50.0, 190.0, 80.0));
        field.add_action(Action::Focus);
        let mut field = SemanticNode::new(NodeKey(2), field);
        field.children = vec![NodeKey(3)];
        let run = text_run("Ada", Rect::new(4.0, 4.0, 40.0, 26.0), None).expect("a text run");
        SemanticFrame {
            name: Some(id.to_owned()),
            top: vec![NodeKey(1), NodeKey(2)],
            nodes: vec![SemanticNode::new(NodeKey(1), button), field, SemanticNode::new(NodeKey(3), run)],
            focus: Some(NodeKey(2)),
        }
    }

    fn apply(&mut self, id: &str, request: &AccessRequest) -> bool {
        self.0.lock().unwrap().push((id.to_owned(), format!("{:?} {:?}", request.action(), request.target())));
        true
    }
}

/// What the tool sees of a window: the button's name and place, and the field's name and text.
#[derive(Debug, PartialEq)]
pub struct Seen {
    pub button: String,
    pub place: [i32; 4],
    pub field: String,
    pub text: String,
}

pub struct Reader(IUIAutomation);

impl Reader {
    pub fn new() -> windows::core::Result<Self> {
        // SAFETY: this thread's COM, for as long as the process lives.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            Ok(Self(CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?))
        }
    }

    fn find(&self, window: windows_sys::Win32::Foundation::HWND, id: &str) -> windows::core::Result<IUIAutomationElement> {
        // SAFETY: interfaces of this thread; the window is this process's.
        unsafe {
            let root = self.0.ElementFromHandle(HWND(window))?;
            let wanted = self.0.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(BSTR::from(id)))?;
            root.FindFirst(TreeScope_Descendants, &wanted)
        }
    }

    /// What the tool calls the window itself.
    pub fn name(&self, window: windows_sys::Win32::Foundation::HWND) -> windows::core::Result<String> {
        // SAFETY: as above.
        unsafe { Ok(self.0.ElementFromHandle(HWND(window))?.CurrentName()?.to_string()) }
    }

    pub fn read(&self, window: windows_sys::Win32::Foundation::HWND) -> windows::core::Result<Seen> {
        let (button, field) = (self.find(window, BUTTON)?, self.find(window, FIELD)?);
        // SAFETY: as above.
        unsafe {
            let at = button.CurrentBoundingRectangle()?;
            let text: IUIAutomationTextPattern = field.GetCurrentPatternAs(UIA_TextPatternId)?;
            Ok(Seen {
                button: button.CurrentName()?.to_string(),
                place: [at.left, at.top, at.right, at.bottom],
                field: field.CurrentName()?.to_string(),
                text: text.DocumentRange()?.GetText(-1)?.to_string(),
            })
        }
    }

    pub fn act(&self, window: windows_sys::Win32::Foundation::HWND) -> windows::core::Result<()> {
        // SAFETY: as above.
        unsafe {
            let button: IUIAutomationInvokePattern =
                self.find(window, BUTTON)?.GetCurrentPatternAs(UIA_InvokePatternId)?;
            button.Invoke()?;
            self.find(window, FIELD)?.SetFocus()
        }
    }
}
