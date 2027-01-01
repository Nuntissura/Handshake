use std::sync::Arc;

use handshake_core::sandbox::{AdapterCapabilities, AdapterId, SandboxAdapterRegistry};
use tauri::State;

pub const KERNEL_SANDBOX_LIST_ADAPTERS_IPC_CHANNEL: &str = "kernel_sandbox_list_adapters";
pub const KERNEL_SANDBOX_CAPABILITIES_IPC_CHANNEL: &str = "kernel_sandbox_capabilities";

#[tauri::command]
pub async fn kernel_sandbox_list_adapters(
    registry: State<'_, Arc<SandboxAdapterRegistry>>,
) -> Result<Vec<AdapterCapabilities>, String> {
    let _ = KERNEL_SANDBOX_LIST_ADAPTERS_IPC_CHANNEL;
    Ok(list_adapters(registry.inner().as_ref()))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn kernel_sandbox_capabilities(
    adapter_id: String,
    registry: State<'_, Arc<SandboxAdapterRegistry>>,
) -> Result<AdapterCapabilities, String> {
    let _ = KERNEL_SANDBOX_CAPABILITIES_IPC_CHANNEL;
    adapter_capabilities(&adapter_id, registry.inner().as_ref())
}

pub fn list_adapters(registry: &SandboxAdapterRegistry) -> Vec<AdapterCapabilities> {
    registry.list()
}

pub fn adapter_capabilities(
    adapter_id: &str,
    registry: &SandboxAdapterRegistry,
) -> Result<AdapterCapabilities, String> {
    let adapter_id = AdapterId::new(adapter_id.trim());
    registry
        .get(&adapter_id)
        .map(|adapter| adapter.capabilities())
        .ok_or_else(|| format!("sandbox adapter not registered: {adapter_id}"))
}
