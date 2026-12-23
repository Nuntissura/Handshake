use std::sync::Arc;

use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::{Harness, Node};
use handshake_core::test_harness::swarm_lane_diagnostics::mounted_cancel::{
    with_mounted_cancel, MountedCancelInputs,
};
use handshake_native::backend_client::OperatorChatClient;
use handshake_native::local_account::AuthenticatedContext;
use handshake_native::operator_chat_pane::{
    OperatorChatLaunchPaneFactory, DETAILS_AUTHOR_ID, ROUTING_CANCEL_AUTHOR_ID,
    ROUTING_REQUEST_AUTHOR_ID, ROUTING_STATUS_AUTHOR_ID,
};
use handshake_native::pane_registry::{
    DirtyState, LockState, PaneAuthority, PaneFactory, PaneRecord, PaneRenderContext, PaneType,
};
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::time::Instant;

fn unique_node<'a>(harness: &'a Harness<'_, PaneRecord>, author_id: &str) -> Node<'a> {
    let mut nodes = harness
        .root()
        .children_recursive()
        .filter(|node| node.accesskit_node().author_id() == Some(author_id));
    let node = nodes.next().expect("mounted control is missing");
    assert!(
        nodes.next().is_none(),
        "duplicate mounted control {author_id}"
    );
    node
}

#[tokio::test(flavor = "current_thread")]
async fn mounted_cancel_for_an_absent_execution_shows_an_unconfirmed_owner_response() {
    // Includes first-run storage, one request and the original infrastructure's retirement.
    let deadline = Instant::now() + std::time::Duration::from_secs(180);
    with_mounted_cancel(deadline, observe_mounted_cancel)
        .await
        .expect("authenticated mounted Cancel");
}

async fn observe_mounted_cancel(input: MountedCancelInputs) -> Result<(), String> {
    let origin = input.origin.as_str();
    let original_deadline = input.original_deadline;
    let execution_id = input.execution_id.as_str();
    let scope = &input.scope;
    let issued: AuthenticatedContext =
        serde_json::from_value(input.issued_auth_context).map_err(|error| error.to_string())?;
    let account = Arc::new(issued.bind(origin, input.channel)?);
    let address: std::net::SocketAddr = origin
        .strip_prefix("http://")
        .ok_or("the mounted server must provide its own loopback origin")?
        .parse()
        .map_err(|_| "expected the bound listener's numeric socket address")?;
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err("the mounted origin is not an owned loopback listener address".into());
    }
    let runtime = Handle::current();
    if runtime.runtime_flavor() != RuntimeFlavor::CurrentThread {
        return Err(
            "the signed request and pending frame must share one current-thread runtime".into(),
        );
    }
    if !account.is_active()
        || account.account_id != scope.owner_account_id.to_string()
        || account.principal_id != scope.actor_principal_id.to_string()
        || account.session_id != scope.authenticated_session_id.to_string()
        || account.access_space_id != scope.access_space_id.to_string()
        || scope.workspace_id.as_str().is_empty()
        || execution_id.is_empty()
    {
        return Err(
            "issued account, workspace and execution must match the owner's original scope".into(),
        );
    }
    let client = OperatorChatClient::new(origin, runtime).with_authenticated_context(Some(account));
    let (client, next_task) = client.with_next_routing_task();
    input
        .requests
        .spawn_retained(async move {
            let task = next_task
                .await
                .expect("the mounted client dispatched its original request");
            task.await
                .expect("the dispatched Native HTTP task retired naturally");
        })
        .map_err(|error| format!("could not retain the original Cancel request: {error}"))?;
    let factory = OperatorChatLaunchPaneFactory::with_client(Arc::new(client));
    let record = PaneRecord::new(
        Arc::from("routing-cancel-proof"),
        PaneType::OperatorChatLaunch,
        scope.workspace_id.as_str(),
        None,
        LockState::Unlocked,
        DirtyState::Clean,
        PaneAuthority::Human,
    );
    let mut harness = Harness::builder()
        .with_size([1440.0, 900.0])
        .build_ui_state(
            move |ui, record| {
                let egui_id = ui.id().with(record.pane_id.as_ref());
                factory.render(ui, &PaneRenderContext { record, egui_id });
            },
            record,
        );
    harness.run();
    unique_node(&harness, DETAILS_AUTHOR_ID).click_accesskit();
    harness.run();
    unique_node(&harness, ROUTING_REQUEST_AUTHOR_ID).focus();
    harness.run();
    let body =
        serde_json::json!({"execution_id": execution_id, "reason": "cancel selected execution"});
    unique_node(&harness, ROUTING_REQUEST_AUTHOR_ID).type_text(&body.to_string());
    harness.run();
    let button = unique_node(&harness, ROUTING_CANCEL_AUTHOR_ID);
    if button.accesskit_node().is_disabled() || Instant::now() >= original_deadline {
        return Err("the mounted Cancel control was not admitted before the deadline".into());
    }
    button.click_accesskit();
    harness.run_steps(2);
    let disclaimer = "Execution readback does not establish process shutdown or drain.";
    let pending = format!(
        "Cancel execution pending for execution {execution_id}; outcome unconfirmed.\n{disclaimer}"
    );
    let final_status = format!("Cancel execution: Backend returned HTTP 500; execution outcome remains unconfirmed. Inspect the original execution before retrying.\n{disclaimer}");
    let saw_pending = unique_node(&harness, ROUTING_STATUS_AUTHOR_ID)
        .accesskit_node()
        .label()
        .as_deref()
        == Some(pending.as_str());
    let disabled_pending = unique_node(&harness, ROUTING_CANCEL_AUTHOR_ID)
        .accesskit_node()
        .is_disabled();
    loop {
        if Instant::now() >= original_deadline {
            return Err(
                "mounted Cancel readback expired; the original task remains with its owner".into(),
            );
        }
        tokio::task::yield_now().await;
        harness.run_steps(1);
        if !unique_node(&harness, ROUTING_CANCEL_AUTHOR_ID)
            .accesskit_node()
            .is_disabled()
        {
            let status = unique_node(&harness, ROUTING_STATUS_AUTHOR_ID);
            let observed = status.accesskit_node().label();
            if observed.as_deref() != Some(final_status.as_str())
                || !saw_pending
                || !disabled_pending
            {
                return Err(format!("unexpected mounted Cancel transition: pending={saw_pending}, disabled={disabled_pending}, readback={observed:?}"));
            }
            return if Instant::now() < original_deadline {
                Ok(())
            } else {
                Err("mounted response retired after its original deadline".into())
            };
        }
        // The original task is joined by the fixture even when this visual observation expires.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}
