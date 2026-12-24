//! S4: a Kumihimo display list drawn on the MT-203 device equals the asset's CPU painting of the same list.

use std::sync::Arc;

use handshake_shell_gate::kumihimo_frame::draw_offscreen;
use handshake_vulkan_renderer::{
    AuthorizationProvenance, ClaimRequest, ClientId, DeviceClass, DeviceFate, GpuOwner, ModuleId,
    NullDiagnostics, OperationId, OperationKind, PolicyRevision, QuotaPolicy, SettleOutcome,
    Settlement,
};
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

#[test]
#[ignore = "requires approved Vulkan hardware and private-desktop preflight"]
fn gpu_readback_matches_the_cpu_painter() {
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
        .expect("attach the gate client");

    let background = ColorToken::SurfacePanel.resolve(Theme::Dark);
    let clear = [background.r, background.g, background.b, background.a];
    let mut text = Text::new(Box::new(BoxText));
    let mut drawn = Vec::new();
    for factor in [1.0, 1.25, 2.0] {
        let scale = Scale::new(factor).expect("a valid scale");
        for (name, cpu, panel) in scenes(scale, &mut text) {
            let claim = client
                .admit(&ClaimRequest {
                    operation: OperationKind::Render,
                    operation_id: OperationId(drawn.len() as u128 + 1),
                    reserve_bytes: RESERVE,
                    provenance: AuthorizationProvenance([9; 32]),
                })
                .expect("admit one draw");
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
            let gpu = draw_offscreen(&client, &claim, frame, clear).expect("draw on the owner");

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
                .settle(&claim, Settlement::clean(SettleOutcome::Completed))
                .expect("settle the finished draw");
            assert_eq!(settled.released_bytes, RESERVE);
            drawn.push(json!({
                "scene": name, "scale": factor, "extent": [cpu.width(), cpu.height()],
                "painted_texels": painted, "passes": gpu.recorded.passes, "draws": gpu.recorded.draws,
                "glyphs": stats.glyphs, "largest_channel_difference": difference,
            }));
        }
    }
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
