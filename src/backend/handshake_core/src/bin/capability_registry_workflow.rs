use std::env;

use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::capability_registry_workflow::{
    repo_root_from_manifest_dir, run_capability_registry_workflow, CapabilityRegistryWorkflowError,
    CapabilityRegistryWorkflowParams,
};
use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
use handshake_core::storage::{init_control_plane_storage_with_config, ControlPlaneStorageConfig};
use uuid::Uuid;

fn usage_string() -> String {
    "usage: capability_registry_workflow run --policy-decision-id <id> [--model-id <id>] [--reviewer-id <id>] [--approve]"
        .to_string()
}

fn take_flag_value(
    args: &mut Vec<String>,
    flag: &str,
) -> Result<String, CapabilityRegistryWorkflowError> {
    if args.is_empty() {
        return Err(CapabilityRegistryWorkflowError::MissingFlagValue {
            flag: flag.to_string(),
        });
    }
    Ok(args.remove(0))
}

#[tokio::main]
async fn main() -> Result<(), String> {
    run().await.map_err(|e| e.to_string())
}

async fn run() -> Result<(), CapabilityRegistryWorkflowError> {
    let mut args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        return Err(CapabilityRegistryWorkflowError::Usage {
            usage: usage_string(),
        });
    }
    let cmd = args.remove(0);
    if cmd != "run" {
        return Err(CapabilityRegistryWorkflowError::UnsupportedCommand { command: cmd });
    }

    let mut policy_decision_id: Option<String> = None;
    let mut reviewer_id: Option<String> = None;
    let mut model_id: Option<String> = None;
    let mut approve = false;
    while let Some(flag) = args.first().cloned() {
        args.remove(0);
        match flag.as_str() {
            "--policy-decision-id" => {
                policy_decision_id = Some(take_flag_value(&mut args, "--policy-decision-id")?);
            }
            "--reviewer-id" => {
                reviewer_id = Some(take_flag_value(&mut args, "--reviewer-id")?);
            }
            "--model-id" => {
                model_id = Some(take_flag_value(&mut args, "--model-id")?);
            }
            "--approve" => approve = true,
            other => {
                return Err(CapabilityRegistryWorkflowError::UnknownFlag {
                    flag: other.to_string(),
                })
            }
        }
    }

    let Some(policy_decision_id) = policy_decision_id else {
        return Err(CapabilityRegistryWorkflowError::PolicyDecisionIdRequired);
    };
    let model_id = model_id
        .or_else(|| env::var("OLLAMA_MODEL").ok())
        .unwrap_or_else(|| "llama3".to_string());

    let repo_root = repo_root_from_manifest_dir()?;
    // The recorder lives in Handshake's embedded store, which one process at a time may open.
    let init_failed = |message: String| CapabilityRegistryWorkflowError::FlightRecorderInit { message };
    let storage_config = ControlPlaneStorageConfig::from_env().map_err(|e| init_failed(e.to_string()))?;
    let control_plane = init_control_plane_storage_with_config(&storage_config)
        .await
        .map_err(|e| init_failed(e.to_string()))?;
    let flight_recorder = SurrealFlightRecorder::new(control_plane.surreal.clone(), 7)
        .map_err(|e| init_failed(e.to_string()))?;
    let trace_id = Uuid::now_v7();

    let registry = CapabilityRegistry::new();
    let params = CapabilityRegistryWorkflowParams {
        trace_id,
        policy_decision_id,
        model_id,
        reviewer_id,
        approve,
        job_id: None,
        workflow_id: None,
    };

    let result =
        run_capability_registry_workflow(&repo_root, &registry, &flight_recorder, params).await;
    // Writes the queued rows before the process ends.
    control_plane
        .surreal
        .shutdown()
        .await
        .map_err(|e| init_failed(e.to_string()))?;
    result?;
    Ok(())
}
