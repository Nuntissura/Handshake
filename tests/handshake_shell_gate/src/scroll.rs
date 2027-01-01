//! AC213-3: a document of 100,000 lines scrolls in a window of 1920 by 1080 pixels at 100 percent, a few lines further
//! in every frame. Measured is all the processor does for a frame until it is handed over, and the graphics card's time.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use handshake_shell_gate::kumihimo_frame::{install_window_painter, FrameSlot, FrameTimes};
use handshake_shell_surface::{PresentConfig, PresentHost, Shell, ShellApp, DEFAULT_RESERVE_PER_WINDOW};
use handshake_shell_window::{
    run as run_loop, CommandSource, Event, LogicalSize, LoopConfig, PhysicalPosition, Placement, WindowClass,
    WindowCommand, WindowEvent, WindowKey, WindowSpec,
};
use handshake_vulkan_renderer::{DeviceClass, ModuleId, NullDiagnostics, PolicyRevision, QuotaPolicy};
use kumihimo_text::editor::{EditKind, Face, TextEdit};
use kumihimo_ui::geom::{Rect, Scale};
use kumihimo_ui::paint::NoResources;
use kumihimo_ui::tokens::TextToken;
use kumihimo_ui::tree::{Interaction, Panel, PanelInputs};
use kumihimo_vulkan::prepare::{prepare_frame, FrameCaps};
use kumihimo_vulkan::UiLimits;

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::SystemInformation::IMAGE_FILE_MACHINE_AMD64;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetSystemTimes, IsWow64Process2};

use crate::{check, fact, page};

const LINES: usize = 100_000;
const WARM_UP: usize = 60;
const MEASURED: usize = 600;
const SIZE: (u32, u32) = (1920, 1080);
const LIMIT: Duration = Duration::from_micros(8330);
/// Three lines, as one turn of the wheel.
const TURN: f64 = 54.0;

static SLOT: FrameSlot = FrameSlot::new();

/// Lines as a programmer has them: code, comments, blank ones and some Japanese.
fn document() -> String {
    let mut text = String::new();
    for line in 0..LINES {
        text += &match line % 10 {
            0 => format!("/// Entry {line} of the register: what it counts and who may change it."),
            1 => format!("pub fn entry_{line}(total: u64, name: &str) -> Result<u64, Refusal> {{"),
            2 => format!("    let wanted = total.checked_mul({line}).ok_or(Refusal::TooLarge)?;"),
            3 => format!("    // 登録番号 {line} を確認してから保存する"),
            4 => "    if name.is_empty() || name.len() > LIMIT { return Err(Refusal::Name(name.to_owned())); }".to_owned(),
            5 => format!("    REGISTER.lock().insert({line}, Entry {{ wanted, name: name.into() }});"),
            6 => "    Ok(wanted)".to_owned(),
            7 => "}".to_owned(),
            8 => String::new(),
            _ => format!("const ENTRY_{line}: u64 = 0x{:016x};", (line as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
        };
        if line + 1 < LINES {
            text.push('\n');
        }
    }
    text
}

#[derive(Default)]
struct Scroll {
    window: Cell<Option<WindowKey>>,
    extent: Rc<Cell<(u32, u32)>>,
    /// Layout and display list of each frame, without the frame's bytes.
    layout: Rc<RefCell<Vec<Duration>>>,
    glyphs: Rc<Cell<usize>>,
    times: RefCell<Vec<FrameTimes>>,
}

impl ShellApp for Scroll {
    fn may_claim(&self) -> Result<(), &'static str> {
        Ok(())
    }

    fn on_event(&self, shell: &Shell<'_>, event: &Event) {
        match event {
            Event::LoopStarted => {
                for monitor in shell.control().monitors() {
                    let (area, scale) = (monitor.bounds.size, monitor.scale.factor());
                    let text = format!("{}x{} at {scale}, primary {}", area.width, area.height, monitor.primary);
                    fact(&format!("machine monitor {:?}", monitor.bounds.origin), text);
                }
                let scale = shell.control().monitors().iter().find(|m| m.primary).map_or(1.0, |m| m.scale.factor());
                let spec = WindowSpec {
                    title: "gate scroll".to_owned(),
                    inner: LogicalSize::new(f64::from(SIZE.0) / scale, f64::from(SIZE.1) / scale),
                    min_inner: None,
                    placement: Placement::At(PhysicalPosition::new(0, 0)),
                    class: WindowClass::Quiet,
                };
                self.window.set(Some(shell.open_window(&CommandSource::host(1), spec).expect("a window")));
            }
            Event::Window { window, event: WindowEvent::Created { .. } } => {
                self.install(shell, *window);
                let show = WindowCommand::Show { activate: false };
                shell.control().command(&CommandSource::host(2), *window, show).expect("the window is shown");
            }
            Event::Window { window, event: WindowEvent::FrameDue { .. } } => {
                SLOT.handed_over();
                self.times.borrow_mut().extend(SLOT.take_times_but_last());
                if self.times.borrow().len() >= WARM_UP + MEASURED {
                    let _ = shell.shutdown(0);
                } else {
                    let _ = shell.damage(*window);
                }
            }
            _ => {}
        }
    }
}

impl Scroll {
    fn install(&self, shell: &Shell<'_>, window: WindowKey) {
        let (design, fonts) = (page::design(), page::fonts());
        let mut edit = TextEdit::new(EditKind::Lines, &document(), TextToken::Mono).expect("the document");
        let (mut panel, mut frame) = (Panel::default(), 0u64);
        let (layout, seen, glyphs) = (self.layout.clone(), self.extent.clone(), self.glyphs.clone());
        let source = move |_: &_, extent: handshake_vulkan_renderer::Extent| {
            let began = std::time::Instant::now();
            let text = &mut *fonts.borrow_mut();
            let (width, height) = (extent.width, extent.height);
            let size = (width as f32, height as f32);
            seen.set((width, height));
            edit.document_mut().expect("a document").scroll_to(design, size, frame as f64 * TURN);
            edit.lay_out(design, text, size).expect("the lines in view");
            frame += 1;
            let (ui, viewport) = (Interaction::default(), Rect::new(0.0, 0.0, size.0, size.1));
            let inputs = PanelInputs { state_rev: frame, ui: &ui, viewport, scale: Scale::ONE, design, author_ids: None };
            let face = Face { id: "gate.document", label: "Document", placeholder: "", focused: true, caret_on: true, reason: None };
            panel.update_with(inputs, text, |b| edit.view(b, &face, size)).expect("the panel");
            layout.borrow_mut().push(began.elapsed());
            if frame == 2 {
                glyphs.set(edit.text_runs(design, size).iter().map(|run| run.character_lengths.len()).sum());
            }
            let lists = [panel.display_list()];
            let (limits, caps) = (UiLimits::default(), FrameCaps::default());
            let made = prepare_frame((width, height), &lists, Scale::ONE, text, &mut NoResources, limits, caps, false);
            Ok((made.expect("a frame"), page::ground()))
        };
        install_window_painter(shell, window, &SLOT, source).expect("the painter");
    }
}

fn spread(name: &str, mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    let at = |part: f64| times.get(((times.len() as f64 * part).ceil() as usize).max(1) - 1).copied().unwrap_or_default();
    let ms = |time: Duration| time.as_secs_f64() * 1000.0;
    let max = times.last().copied().unwrap_or_default();
    fact(&format!("scroll {name} ms"), format!("p50 {:.3}, p99 {:.3}, max {:.3}", ms(at(0.5)), ms(at(0.99)), ms(max)));
    max
}

/// Whether the processor itself is x64, also when Windows translates this program for another one.
fn native_x64() -> bool {
    let (mut process, mut native) = (0, 0);
    // SAFETY: this process, and two numbers that outlive the call.
    let known = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } != 0;
    known && native == IMAGE_FILE_MACHINE_AMD64
}

/// The busy and the whole time of all processors so far.
fn processor() -> (u64, u64) {
    let mut times = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 3];
    let [idle, kernel, user] = &mut times;
    // SAFETY: three times that outlive the call.
    unsafe { GetSystemTimes(idle, kernel, user) };
    let [idle, kernel, user] = times.map(|t| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime));
    (kernel + user - idle, kernel + user)
}

pub fn run() {
    let policy = QuotaPolicy::Configured {
        revision: PolicyRevision(1),
        limit_bytes: 2 * DEFAULT_RESERVE_PER_WINDOW,
        max_claims: 2,
        max_in_flight_per_claim: 16,
    };
    let app = Rc::new(Scroll::default());
    let host = PresentHost::open(PresentConfig::new(policy, ModuleId(213)), Arc::new(NullDiagnostics), app.clone());
    let host = host.unwrap_or_else(|reason| panic!("no device: {reason:?}"));
    let card = host.owner().identity();
    let x64 = native_x64();
    check(11, x64 && card.class == DeviceClass::Discrete, "x64 PC with a card of its own", format!("x64 {x64}, {:?}", card.class));
    fact("machine architecture", if x64 { "x86_64" } else { "other" });
    fact("machine card", &card.name);
    fact("machine driver", format!("{} {} {}", card.driver_name, card.driver_info, card.driver_version));
    fact("machine Vulkan", format!("{:?}", card.api_version));
    let before = processor();
    let ended = run_loop(LoopConfig::default(), host.clone());
    let after = processor();
    check(1, host.owner().counters().generations == 1, "one device was made", format!("{:?}", host.owner().counters()));
    check(3, ended.is_ok(), "the scroll run ended", format!("{ended:?} {:?}", host.report()));
    let times = app.times.borrow();
    let measured: Vec<&FrameTimes> = times.iter().skip(WARM_UP).take(MEASURED).collect();
    let totals: Vec<Duration> = measured.iter().filter_map(|t| Some(t.whole? + t.gpu?)).collect();
    check(3, app.extent.get() == SIZE, "1920 by 1080 pixels", format!("{:?}", app.extent.get()));
    let all = totals.len() == MEASURED;
    check(3, all, "600 frames have both times", format!("{} of {}", totals.len(), measured.len()));
    fact("scroll characters in view", app.glyphs.get());
    let part = |f: fn(&FrameTimes) -> Duration| measured.iter().map(|t| f(t)).collect::<Vec<_>>();
    spread("layout and display list", app.layout.borrow().iter().skip(WARM_UP).take(MEASURED).copied().collect());
    spread("layout, list and frame bytes", part(|t| t.source));
    spread("images, buffers and pipeline", part(|t| t.objects));
    spread("of those the asset's pipeline", part(|t| t.pipeline));
    spread("recording", part(|t| t.record));
    spread("processor, handed over", part(|t| t.whole.unwrap_or_default()));
    spread("graphics card", part(|t| t.gpu.unwrap_or_default()));
    let (busy, all_time) = (after.0 - before.0, after.1 - before.1);
    fact("scroll other load", format!("{:.0}% of the machine's processors were busy", 100.0 * busy as f64 / all_time.max(1) as f64));
    let mut slow: Vec<(usize, &&FrameTimes)> = measured.iter().enumerate().collect();
    slow.sort_by_key(|(_, t)| std::cmp::Reverse(t.whole.unwrap_or_default() + t.gpu.unwrap_or_default()));
    let ms = |time: Duration| time.as_secs_f64() * 1000.0;
    for (place, (at, t)) in slow.iter().take(12).enumerate() {
        let (whole, gpu) = (ms(t.whole.unwrap_or_default()), ms(t.gpu.unwrap_or_default()));
        let text = format!(
            "frame {at}: whole {whole:.2} = source {:.2} + objects {:.2} (pipeline {:.2}) + recording {:.2} + rest; card {gpu:.2}",
            ms(t.source), ms(t.objects), ms(t.pipeline), ms(t.record)
        );
        fact(&format!("scroll slow {:02}", place + 1), text);
    }
    let over = totals.iter().filter(|time| **time > LIMIT).count();
    let max = spread("total", totals);
    check(3, all && max <= LIMIT, "every frame at most 8.33 ms", format!("max {max:?}, {over} of {MEASURED} over"));
}
