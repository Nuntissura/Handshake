//! S4: a Kumihimo display list drawn on the MT-203 device equals the asset's CPU painting of the same list.

use std::sync::Arc;
use std::time::Duration;

use handshake_shell_gate::kumihimo_frame::{FrameSlot, draw_offscreen};
use handshake_vulkan_renderer::{
    ClientId, DeviceClass, DeviceFate, GpuOwner, MAX_WAIT, ModuleId, NullDiagnostics,
    PolicyRevision, PortClient, PortGrant, QuotaPolicy, SubmissionObservation, SubmissionState,
    port::{self, ByteQuantity, GpuClientPort, SettleOutcome, Settlement},
};
use kumihimo_vulkan::borrowed::ReleaseAuthorization;
use kumihimo_ui::gallery::{self, GalleryIcons, Scene};
use kumihimo_ui::geom::Scale;
use kumihimo_ui::paint::Canvas;
use kumihimo_ui::text::{BoxText, Text};
use kumihimo_ui::tokens::{ColorToken, Theme};
use kumihimo_ui::tree::{Interaction, Panel};
use kumihimo_vulkan::prepare::{FrameCaps, prepare_frame};
use kumihimo_vulkan::ui::UiLimits;
use serde_json::json;

const RESERVE: u64 = 256 << 20;
const COMPLETED: SubmissionState = SubmissionState::Finished(SubmissionObservation::Completed);

// Keep the same bounded cleanup on an early test failure. A refused drain still keeps the slot.
struct DrainOnExit(&'static FrameSlot);

impl Drop for DrainOnExit {
    fn drop(&mut self) {
        if let Err(error) = self.0.drain(MAX_WAIT) {
            eprintln!("Kumihimo pass still held at exit: {error}");
        }
    }
}

fn admit(client: &PortClient, operation_id: u128) -> PortGrant {
    let request = port::AdmissionRequest {
        operation: port::GpuOperation::Render,
        operation_id,
        requested_bytes: RESERVE,
        provenance: [9; 32],
        module: port::ModuleRef(1),
        client: port::ClientRef(1),
        device: port::DeviceRef::Id(client.device_id()),
    };
    let grant = client.admit(&request, &|| false).expect("admit one draw");
    let info = grant.info();
    assert_eq!((info.module, info.client), (request.module, request.client));
    assert_eq!((info.operation, info.operation_id), (request.operation, operation_id));
    assert_eq!((info.backend, info.issuer), (port::Backend::Vulkan, port::GrantIssuer::Host));
    assert_eq!((info.policy_revision, info.budget_bytes), (7, RESERVE));
    assert_eq!(info.device_id, client.device_id());
    assert_eq!(info.generation, client.device().expect("bound device").generation);
    grant
}

fn clean(outcome: SettleOutcome) -> Settlement {
    Settlement {
        in_flight: 0,
        retained: ByteQuantity::Measured(0),
        peak: ByteQuantity::Unknown,
        evictions: 0,
        native_driver: ByteQuantity::Unknown,
        outcome,
    }
}

/// The asset's own scenes: toolbar, tabs, slider and layer row (text, icons, an image, borders and fills), and
/// the type specimen.
fn scenes(scale: Scale, text: &mut Text) -> Vec<(&'static str, Canvas, Panel)> {
    let ui = Interaction::default();
    let mut scenes: Vec<_> = Scene::ALL
        .into_iter()
        .map(|scene| {
            let (cpu, panel, _) = gallery::render(scene, scale, Theme::Dark, &ui, text);
            (scene.name(), cpu, panel)
        })
        .collect();
    let (cpu, panel, _) = gallery::render_specimen(scale, Theme::Dark, text, 640.0, 360.0);
    scenes.push(("specimen", cpu, panel));
    scenes
}

fn largest_difference(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .expect("texels")
}

fn open() -> (GpuOwner, PortClient) {
    let policy = QuotaPolicy::Configured {
        revision: PolicyRevision(7),
        limit_bytes: RESERVE,
        max_claims: 1,
        max_in_flight_per_claim: 1,
    };
    let owner = GpuOwner::open(policy, Arc::new(NullDiagnostics)).expect("open the Vulkan owner");
    let device = owner.identity();
    assert!(!matches!(
        device.class,
        DeviceClass::Cpu | DeviceClass::Other
    ));
    let client = owner
        .attach_client(ModuleId(1), ClientId(1))
        .expect("attach the gate client")
        .into_port();

    assert_eq!(client.identity().key, device.key);
    (owner, client)
}

#[test]
#[ignore = "requires approved Vulkan hardware and private-desktop preflight"]
fn gpu_readback_matches_the_cpu_painter() {
    static FRAMES: FrameSlot = FrameSlot::new();
    let (owner, client) = open();
    let _cleanup = DrainOnExit(&FRAMES);
    let device = owner.identity();

    let background = ColorToken::SurfacePanel.resolve(Theme::Dark);
    let clear = [background.r, background.g, background.b, background.a];
    let mut text = Text::new(Box::new(BoxText));
    let mut drawn = Vec::new();
    for factor in [1.0, 1.25, 2.0] {
        let scale = Scale::new(factor).expect("a valid scale");
        for (name, cpu, panel) in scenes(scale, &mut text) {
            let claim = admit(&client, drawn.len() as u128 + 1);
            let frame = prepare_frame(
                (cpu.width(), cpu.height()),
                &[panel.display_list()],
                scale,
                &mut text,
                &mut GalleryIcons::default(),
                UiLimits::default(),
                FrameCaps::default(),
                false,
            )
            .expect("prepare the display list");
            let stats = frame.stats();
            assert_eq!(
                (stats.glyph_refusals, stats.missing_resources),
                (0, 0),
                "{name}"
            );
            let pending = draw_offscreen(&FRAMES, &client, &claim, frame, clear);
            let result = pending.and_then(|submitted| submitted.read());
            let retired = FRAMES.drain(MAX_WAIT).expect("retire original pass");
            let gpu = result.expect("draw on the owner");
            let retired = retired.expect("one pass");
            assert_eq!(retired.submission, Some(COMPLETED));
            assert_eq!(retired.generation, claim.info().generation);
            assert_eq!(retired.authorization, ReleaseAuthorization::Retired { generation: 1 });

            // A list that drew nothing would equal an equally blank painting.
            let painted = cpu.rgba().chunks_exact(4).filter(|p| **p != clear).count();
            assert!(painted > 0 && gpu.recorded.draws > 0, "{name} is blank");
            let difference = largest_difference(cpu.rgba(), &gpu.rgba);
            assert!(
                difference <= 1,
                "{name} at {factor}: channels differ by {difference}"
            );

            assert_eq!(client.poll(), Ok(()));
            assert_eq!(owner.usage().owned_resources, 0, "{name} left resources");
            let settled = client
                .settle(&claim, clean(SettleOutcome::Completed))
                .expect("settle the finished draw");
            assert_eq!(settled.grant, claim.info());
            assert_eq!(settled.observed.completed, 1);
            assert_eq!(settled.released_bytes, RESERVE);
            drawn.push(json!({
                "scene": name, "scale": factor, "extent": [cpu.width(), cpu.height()],
                "painted_texels": painted, "passes": gpu.recorded.passes, "draws": gpu.recorded.draws,
                "glyphs": stats.glyphs, "largest_channel_difference": difference,
            }));
        }
    }
    assert_eq!(drawn.len(), 15);
    assert_eq!((client.counters().settled, client.counters().outstanding), (15, 0));
    assert!(FRAMES.drain(Duration::ZERO).expect("shutdown drain").is_none());
    drop(client);
    let shutdown = owner.close();
    assert!(shutdown.is_settled(), "{shutdown:?}");
    assert_eq!(shutdown.device, DeviceFate::Destroyed);
    println!(
        "S4_KUMIHIMO_DISPLAY_LIST {}",
        json!({
            "device": {
                "vendor_id": device.key.vendor_id, "device_id": device.key.device_id,
                "class": device.class.key(), "api_version": device.api_version,
                "driver_version": device.driver_version,
            },
            "draws": drawn,
        })
    );
}

#[cfg(feature = "fault-seam")]
#[test]
#[ignore = "requires approved Vulkan hardware and private-desktop preflight"]
fn canceled_pass_retires_and_loss_rebinds_before_redraw() {
    use handshake_shell_gate::kumihimo_frame::DrawError;
    use handshake_vulkan_renderer::{DeviceFault, SubmitRefusal, created, lose_next_submissions, loss_requested};
    use std::time::Instant;

    static FRAMES: FrameSlot = FrameSlot::new();
    let (owner, client) = open();
    let _cleanup = DrainOnExit(&FRAMES);
    assert_eq!(created(), (1, 1));
    let scale = Scale::new(1.0).unwrap();
    let mut text = Text::new(Box::new(BoxText));
    let (cpu, panel, _) = gallery::render(
        Scene::LayerRow, scale, Theme::Dark, &Interaction::default(), &mut text,
    );
    let background = ColorToken::SurfacePanel.resolve(Theme::Dark);
    let clear = [background.r, background.g, background.b, background.a];
    let mut prepare = || {
        prepare_frame(
            (cpu.width(), cpu.height()),
            &[panel.display_list()],
            scale,
            &mut text,
            &mut GalleryIcons::default(),
            UiLimits::default(),
            FrameCaps::default(),
            false,
        ).expect("prepare layer row")
    };

    let canceled = admit(&client, 1);
    let pending = draw_offscreen(&FRAMES, &client, &canceled, prepare(), clear).expect("submit");
    // No poll yet. Pending describes what the ledger knows, independent of hardware speed.
    assert_eq!(pending.submission().state(), SubmissionState::Pending);
    let before = owner.usage();
    assert_eq!((before.leases, before.in_flight), (1, 1));
    assert!(before.owned_resources > 0 && before.owned_staging_bytes > 0);
    drop(pending);
    assert!(matches!(
        draw_offscreen(&FRAMES, &client, &canceled, prepare(), clear),
        Err(DrawError::Occupied)
    ));
    assert_eq!(owner.usage(), before);
    assert_eq!(
        client.settle(&canceled, clean(SettleOutcome::Canceled)),
        Err(port::SettleError::InFlight { in_flight: 1 })
    );
    let retired = FRAMES.drain(MAX_WAIT).expect("drain canceled pass").unwrap();
    assert_eq!(retired.submission, Some(COMPLETED));
    assert_eq!(retired.authorization, ReleaseAuthorization::Retired { generation: 1 });
    assert!(FRAMES.drain(Duration::ZERO).unwrap().is_none());
    assert_eq!((owner.usage().leases, owner.usage().owned_resources), (0, 0));
    let receipt = client.settle(&canceled, clean(SettleOutcome::Canceled)).expect("cancel readback");
    assert_eq!((receipt.observed.completed, receipt.released_bytes), (1, RESERVE));

    let old = admit(&client, 2);
    let rendered = draw_offscreen(&FRAMES, &client, &old, prepare(), clear)
        .and_then(|pending| pending.read())
        .expect("real draw before loss");
    assert!(rendered.recorded.draws > 0 && largest_difference(cpu.rgba(), &rendered.rgba) <= 1);
    assert_eq!((owner.usage().in_flight, owner.usage().leases), (0, 1));
    assert_eq!(owner.counters().completed, 2);
    // Only the designated empty submission is withheld, after both real draws completed.
    lose_next_submissions(1);
    assert_eq!(
        client.try_loss(&old, Instant::now() + MAX_WAIT),
        Err(SubmitRefusal::Device(DeviceFault::Lost { generation: 1 }))
    );
    assert!(!loss_requested());
    assert_eq!(client.authorize(&old), Err(port::ClientRefusal::Lost { generation: 1 }));
    let retired = FRAMES.drain(MAX_WAIT).expect("retire lost pass").unwrap();
    assert_eq!(retired.submission, Some(COMPLETED));
    assert_eq!(retired.authorization, ReleaseAuthorization::HandlesToReleaseAfterLoss { generation: 1 });
    assert_eq!((owner.usage().owned_resources, owner.usage().leases), (0, 0));
    assert_eq!(owner.usage().charged_bytes, RESERVE);

    assert_eq!(owner.rebind_device(), Ok(2));
    let new = client.rebind(&old, &|| false).expect("move the reservation");
    let info = new.info();
    assert_ne!(info.id, old.info().id);
    assert_eq!(info, port::GrantInfo { id: info.id, generation: 2, ..old.info() });
    assert_eq!(created(), (2, 2));
    assert_eq!((owner.usage().charged_bytes, owner.usage().open_claims), (RESERVE, 1));
    assert_eq!(client.authorize(&old), Err(port::ClientRefusal::Lost { generation: 1 }));
    assert_eq!(client.lease(&old).err(), Some(port::ClientRefusal::Lost { generation: 1 }));
    assert!(matches!(
        client.submit(&old, |_| Ok(())),
        Err(SubmitRefusal::NotAuthorized(handshake_vulkan_renderer::AuthorizeRefusal::Lost { generation: 1 }))
    ));
    let result = draw_offscreen(&FRAMES, &client, &new, prepare(), clear).and_then(|pending| pending.read());
    let retired = FRAMES.drain(MAX_WAIT).expect("retire replacement pass").unwrap();
    assert_eq!(retired.submission, Some(COMPLETED));
    assert_eq!(retired.authorization, ReleaseAuthorization::Retired { generation: 2 });
    let redrawn = result.expect("redraw on replacement");
    let difference = largest_difference(cpu.rgba(), &redrawn.rgba);
    assert!(redrawn.recorded.draws > 0 && difference <= 1);
    let settled = client.settle(&new, clean(SettleOutcome::Completed)).expect("settle successor");
    assert_eq!(settled.observed, port::WorkObserved { completed: 2, lost: 1, no_effect: 0 });
    assert_eq!(settled.released_bytes, RESERVE);
    assert!(FRAMES.drain(Duration::ZERO).expect("shutdown drain").is_none());
    let usage = owner.usage();
    assert_eq!((usage.charged_bytes, usage.owned_resources, usage.leases, usage.in_flight), (0, 0, 0, 0));
    let counts = owner.counters();
    assert_eq!((counts.completed, counts.completed_lost, counts.device_losses, counts.rebound), (3, 1, 1, 1));
    assert_eq!(counts.resources_made, counts.resources_ended);
    drop(client);
    let shutdown = owner.close();
    assert!(shutdown.is_settled() && shutdown.device == DeviceFate::Destroyed);
    println!("S4_KUMIHIMO_RETIREMENT {}", json!({
        "canceled_resources": before.owned_resources,
        "canceled_staging_bytes": before.owned_staging_bytes,
        "completed": counts.completed, "lost": counts.completed_lost,
        "original": old.info().generation, "replacement": info.generation,
        "released_bytes": settled.released_bytes, "draws": redrawn.recorded.draws,
        "largest_channel_difference": difference,
        "resources_made": counts.resources_made, "resources_ended": counts.resources_ended,
    }));
}

#[cfg(windows)]
mod window_client {
    use super::*;
    use handshake_shell_gate::kumihimo_frame::install_window_painter;
    use handshake_shell_surface::{ContentRefusal, FrameReadback, PresentConfig, PresentHost, Shell, ShellApp};
    use handshake_shell_window::{
        CommandSource, DispatchedWake, Display, Event, LogicalSize, LoopConfig, PhysicalPosition,
        Placement, WakeLane, WindowClass, WindowCommand, WindowEvent, WindowKey, WindowSpec,
    };
    use handshake_vulkan_renderer::{AttachmentFormat, ClaimInfo, Extent, OperationKind, RecordAborted};
    use kumihimo_ui::{geom::Rect, paint::paint};
    use std::cell::{Cell, RefCell};
    use std::io::Write;
    use std::rc::Rc;
    use std::time::Instant;

    static ROOT: FrameSlot = FrameSlot::new();
    static DETACHED: FrameSlot = FrameSlot::new();
    const TICK: Duration = Duration::from_millis(10);
    const SHOTS: [(&str, Scene); 3] = [
        ("root.rgba", Scene::Toolbar),
        ("detached.rgba", Scene::LayerRow),
        ("survivor.rgba", Scene::Slider),
    ];

    fn panel(scene: Scene, size: Extent) -> (Panel, Text, Scale) {
        let scale = Scale::new(1.0).unwrap();
        let mut text = Text::new(Box::new(BoxText));
        let mut panel = Panel::default();
        let viewport = Rect::xywh(0.0, 0.0, size.width as f32, size.height as f32);
        panel.update(1, &Interaction::default(), viewport, scale, Theme::Dark, &mut text,
            |builder| scene.build(builder)).expect("build gallery scene");
        (panel, text, scale)
    }

    struct Windows {
        keys: Cell<Option<[WindowKey; 2]>>,
        claims: [Rc<Cell<Option<ClaimInfo>>>; 2],
        survivor: Rc<Cell<bool>>,
        lane: RefCell<Option<WakeLane>>,
        started: Instant,
        requested_at: Cell<Option<u64>>,
        captures: RefCell<Vec<(FrameReadback, u64)>>,
    }

    impl Windows {
        fn install(&self, shell: &Shell<'_>, key: WindowKey) {
            let state = shell.control().window_state(key).unwrap();
            assert!(state.display == Display::Hidden && !state.focused);
            assert!(shell.presentation(key).unwrap().swapchain.is_some());
            let i = self.keys.get().unwrap().iter().position(|k| *k == key).unwrap();
            let slot = [&ROOT, &DETACHED][i];
            let claim = self.claims[i].clone();
            let survivor = self.survivor.clone();
            install_window_painter(shell, key, slot, move |info, extent| {
                if claim.replace(Some(*info)).is_some_and(|prior| prior != *info) {
                    return Err(RecordAborted);
                }
                let scene = SHOTS[if i == 0 && survivor.get() { 2 } else { i }].1;
                let (panel, mut text, scale) = panel(scene, extent);
                let frame = prepare_frame(
                    (extent.width, extent.height), &[panel.display_list()], scale, &mut text,
                    &mut GalleryIcons::default(), UiLimits::default(), FrameCaps::default(), false,
                ).map_err(|_| RecordAborted)?;
                let stats = frame.stats();
                if stats.glyph_refusals != 0 || stats.missing_resources != 0 {
                    return Err(RecordAborted);
                }
                let bg = ColorToken::SurfacePanel.resolve(Theme::Dark);
                Ok((frame, [bg.r, bg.g, bg.b, bg.a]))
            }).expect("install window painter");
            assert!(matches!(
                install_window_painter(shell, key, slot, |_, _| Err(RecordAborted)),
                Err(ContentRefusal::AlreadyInstalled)
            ));
            shell.control().command(&CommandSource::host(213), key,
                WindowCommand::Show { activate: false }).expect("show quietly");
        }

        fn advance(&self, shell: &Shell<'_>) -> bool {
            let [root, detached] = self.keys.get().unwrap();
            let mut captures = self.captures.borrow_mut();
            let index = captures.len();
            if index == 2 && !self.survivor.get() {
                let report = shell.report();
                if shell.control().window_state(detached).is_some()
                    || report.targets_released != 1 || report.claims_settled != 1
                {
                    return false;
                }
                assert_eq!(shell.owner().usage().open_claims, 1);
                self.survivor.set(true);
            }
            let key = if index == 1 { detached } else { root };
            let Some(state) = shell.control().window_state(key) else { return false };
            assert!(state.class == WindowClass::Quiet && !state.focused);
            let Some(view) = shell.presentation(key) else { return false };
            let (Some(chain), Some(progress)) = (view.swapchain, view.progress) else { return false };
            if state.display != Display::Normal || view.suspended
                || shell.control().frame_progress(key).unwrap().waiting.is_some()
            {
                return false;
            }
            let Some(before) = self.requested_at.get() else {
                shell.capture_next(key).expect("capture the next presented image");
                self.requested_at.set(Some(progress.presented));
                return false;
            };
            let Some(result) = shell.take_capture(key) else { return false };
            let frame = result.expect("read the swapchain image");
            assert!(progress.presented > before);
            assert_eq!(frame.extent, chain.extent);
            assert_eq!((frame.extent.width, frame.extent.height), (state.inner.width, state.inner.height));
            captures.push((frame, progress.presented));
            self.requested_at.set(None);
            if index == 1 {
                assert_eq!(shell.owner().usage().open_claims, 2);
                shell.close_window(detached).expect("close only the detached window");
            }
            captures.len() == SHOTS.len()
        }
    }

    impl ShellApp for Windows {
        fn on_event(&self, shell: &Shell<'_>, event: &Event) {
            match event {
                Event::LoopStarted => {
                    let lane = shell.control().open_wake_lane().unwrap();
                    lane.request(0, TICK).unwrap();
                    self.lane.replace(Some(lane));
                    let open = |name: &str, x, inner| shell.open_window(&CommandSource::host(213), WindowSpec {
                        title: name.into(),
                        inner,
                        min_inner: None,
                        placement: Placement::At(PhysicalPosition::new(x, 40)),
                        class: WindowClass::Quiet,
                    }).expect("request quiet window");
                    self.keys.set(Some([
                        open("Root", 40, LogicalSize::new(360.0, 120.0)),
                        open("Detached", 480, LogicalSize::new(400.0, 160.0)),
                    ]));
                }
                Event::Window { window, event: WindowEvent::Created { .. } } => self.install(shell, *window),
                _ => {}
            }
        }

        fn on_wake(&self, shell: &Shell<'_>, wake: &DispatchedWake<'_>) {
            let Some(lane) = self.lane.borrow_mut().take() else { return };
            assert_eq!(lane.id(), wake.lane());
            let stop = self.started.elapsed() >= Duration::from_secs(15) || shell.report().errors != 0;
            if stop || self.advance(shell) {
                lane.cancel();
                shell.shutdown(i32::from(stop)).expect("request shutdown");
            } else {
                lane.request(0, TICK).unwrap();
                self.lane.replace(Some(lane));
            }
        }
    }

    fn capture_directory() -> std::path::PathBuf {
        let path = |name: &str| std::path::PathBuf::from(std::env::var_os(name).expect(name));
        let root = path("HANDSHAKE_ARTIFACTS_ROOT").canonicalize().unwrap().join("WP-KERNEL-012/MT-203");
        let requested = path("HSK_SHELL_GATE_CAPTURES");
        assert!(requested.is_absolute());
        let parent = requested.parent().unwrap().canonicalize().expect("existing proof directory");
        assert!(parent.starts_with(&root), "captures outside the MT proof directory");
        let dir = parent.join(requested.file_name().unwrap());
        std::fs::create_dir(&dir).expect("fresh capture directory");
        assert_eq!(dir.canonicalize().unwrap(), dir);
        dir
    }

    #[test]
    #[ignore = "requires an attested private desktop, fresh capture path and Vulkan hardware preflight"]
    fn root_and_detached_present_and_release() {
        let dir = capture_directory();
        let _cleanup = [DrainOnExit(&ROOT), DrainOnExit(&DETACHED)];
        let config = PresentConfig::new(QuotaPolicy::Configured {
            revision: PolicyRevision(214),
            limit_bytes: 4 << 30,
            max_claims: 2,
            max_in_flight_per_claim: 64,
        }, ModuleId(214));
        let app = Rc::new(Windows {
            keys: Cell::new(None),
            claims: Default::default(),
            survivor: Rc::default(),
            lane: RefCell::new(None),
            started: Instant::now(),
            requested_at: Cell::new(None),
            captures: RefCell::new(Vec::new()),
        });
        let host = PresentHost::open(config, Arc::new(NullDiagnostics), app.clone()).expect("open presenter");
        let device = host.owner().identity();
        let binding = host.owner().device().expect("live Vulkan device");
        assert_eq!(binding.key, device.key);
        assert!(!binding.lost && !matches!(device.class, DeviceClass::Cpu | DeviceClass::Other));

        let run = handshake_shell_window::run(LoopConfig::default(), host.clone()).expect("quiet loop");
        let report = host.report();
        assert_eq!(run.exit_code, 0, "{} captures, {report:?}", app.captures.borrow().len());
        assert_eq!((run.windows_created, run.windows_destroyed, run.windows_left, run.quiet_broken), (2, 2, 0, 0));
        assert_eq!((report.surfaces_made, report.surfaces_released, report.targets_released), (2, 2, 2));
        assert_eq!((report.claims_settled, report.claims_abandoned, report.captures), (2, 0, 3));
        assert_eq!((report.errors, report.device_losses, report.closes_unproven), (0, 0, 0));
        let shutdown = report.shutdown.expect("owner shutdown");
        assert!(shutdown.is_settled() && shutdown.device == DeviceFate::Destroyed, "{shutdown:?}");
        let counters = host.owner().counters();
        assert_eq!(host.owner().usage().owned_resources, 0);
        assert_eq!(counters.resources_made, counters.resources_ended);
        for slot in [&ROOT, &DETACHED] {
            assert!(slot.drain(Duration::ZERO).expect("window pass drained").is_none());
        }

        let keys = app.keys.get().unwrap();
        let claims = app.claims.each_ref().map(|c| c.get().expect("window claim"));
        assert_ne!(keys[0], keys[1]);
        assert_ne!(claims[0].id, claims[1].id);
        assert_ne!(claims[0].client, claims[1].client);
        for (claim, key) in claims.iter().zip(keys) {
            assert_eq!(claim.operation, OperationKind::Display);
            assert_eq!(claim.operation_id.0, u128::from(key.number()));
            assert_eq!(claim.client, ClientId(config.client_base + key.number()));
            assert_eq!((claim.module, claim.reserved_bytes), (config.module, config.reserve_per_window));
            assert_eq!((claim.device, claim.generation), (binding.key, binding.generation));
        }

        let mut captures = app.captures.borrow_mut();
        assert_eq!(captures.len(), SHOTS.len());
        assert_ne!(captures[0].0.extent, captures[1].0.extent);
        assert_eq!(captures[0].0.extent, captures[2].0.extent);
        assert!(captures[2].1 > captures[0].1);
        let mut evidence = Vec::new();
        for (i, ((capture, presented), (file, scene))) in captures.iter_mut().zip(SHOTS).enumerate() {
            assert_eq!(capture.format, AttachmentFormat::Bgra8Unorm);
            let size = capture.extent;
            for pixel in capture.texels.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
            std::fs::File::create_new(dir.join(file)).expect("fresh image")
                .write_all(&capture.texels).expect("save RGBA8");
            let (panel, mut text, scale) = panel(scene, size);
            let bg = ColorToken::SurfacePanel.resolve(Theme::Dark);
            let mut cpu = Canvas::new(size.width, size.height, bg).unwrap();
            paint(&mut cpu, panel.display_list(), scale, &mut text, &mut GalleryIcons::default());
            let painted = capture.texels.chunks_exact(4).filter(|p| **p != [bg.r, bg.g, bg.b, bg.a]).count();
            let delta = largest_difference(cpu.rgba(), &capture.texels);
            assert!(painted > 0 && delta <= 1, "{file}: painted {painted}, difference {delta}");
            let key = keys[i % 2];
            evidence.push(json!({
                "file": file, "scene": scene.name(), "extent": [size.width, size.height],
                "window": key.number(), "client": claims[i % 2].client.0, "presented": *presented,
                "painted_texels": painted, "largest_channel_difference": delta,
            }));
        }
        assert!(captures[0].0.texels != captures[2].0.texels, "stale survivor image");
        println!("S4_KUMIHIMO_WINDOWS {}", json!({
            "vendor_id": device.key.vendor_id, "device_id": device.key.device_id,
            "generation": binding.generation, "captures": evidence, "claims_settled": report.claims_settled,
            "targets_released": report.targets_released, "open_claims": shutdown.open_claims,
            "charged_bytes": shutdown.charged_bytes, "in_flight": shutdown.in_flight,
            "leases": shutdown.leases, "quiet_broken": run.quiet_broken,
            "resources_made": counters.resources_made, "resources_ended": counters.resources_ended,
        }));
    }
}
