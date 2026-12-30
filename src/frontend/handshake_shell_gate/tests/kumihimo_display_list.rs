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
