//! First display is a lifetime boundary for installing the UI Automation adapter.
#![cfg(windows)]
#![allow(unsafe_code)]

#[path = "../../window/tests/support/mod.rs"]
mod support;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use handshake_shell_accessibility::{Accessibility, AttachRefusal};
use handshake_shell_window::{
    CommandSource, Display, Event, LogicalSize, LoopConfig, Placement, WindowClass, WindowCommand,
    WindowEvent, WindowSpec,
};
use support::{must_stay_inactive, on_private_desktop, run_script, stop_watching};
use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;

#[test]
fn show_and_hide_before_event_delivery_refuses_both_existing_and_late_hubs() {
    on_private_desktop(Duration::from_secs(30), || {
        let checked = Rc::new(Cell::new(false));
        let observed = Rc::clone(&checked);
        let hub = RefCell::new(Accessibility::new());
        let report = run_script(
            LoopConfig::default(),
            move |control, event| {
                hub.borrow_mut().feed(&event);
                match event {
                    Event::LoopStarted => {
                        let spec = WindowSpec {
                            title: "Accessibility attach".to_owned(),
                            inner: LogicalSize::new(200.0, 100.0),
                            min_inner: None,
                            placement: Placement::System,
                            class: WindowClass::Quiet,
                        };
                        control
                            .create_window(&CommandSource::host(1), spec)
                            .unwrap();
                    }
                    Event::Window {
                        window,
                        event: WindowEvent::Created { .. },
                    } => {
                        let hwnd = control.native_window(window).unwrap().win32().hwnd.get();
                        must_stay_inactive(hwnd);
                        control
                            .command(
                                &CommandSource::host(2),
                                window,
                                WindowCommand::Show { activate: false },
                            )
                            .unwrap();
                        // SAFETY: this reads the live HWND owned by our private-desktop loop.
                        assert_ne!(unsafe { IsWindowVisible(hwnd) }, 0);
                        control
                            .command(&CommandSource::host(3), window, WindowCommand::Hide)
                            .unwrap();
                        assert_eq!(
                            control.window_state(window).unwrap().display,
                            Display::Hidden
                        );
                        assert_eq!(
                            hub.borrow_mut().attach(control, window),
                            Err(AttachRefusal::AlreadyShown)
                        );
                        assert!(!hub.borrow().windows().contains(&window));

                        let mut late = Accessibility::new();
                        assert_eq!(
                            late.attach(control, window),
                            Err(AttachRefusal::AlreadyShown)
                        );
                        assert!(late.windows().is_empty());
                        control
                            .command(&CommandSource::host(4), window, WindowCommand::Destroy)
                            .unwrap();
                        stop_watching(hwnd);
                        observed.set(true);
                    }
                    Event::Window {
                        event: WindowEvent::Destroyed,
                        ..
                    } => control.begin_shutdown().unwrap(),
                    Event::ShutdownBegan => control.finish(0).unwrap(),
                    _ => {}
                }
            },
            |_, _| {},
        )
        .unwrap();
        assert!(checked.get());
        assert_eq!(report.quiet_broken, 0);
        assert_eq!(report.windows_left, 0);
    });
}
