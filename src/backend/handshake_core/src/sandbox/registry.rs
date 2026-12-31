use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

use tokio_util::sync::CancellationToken;

use super::{
    windows_native_jail_unavailable_capabilities, AdapterCapabilities, AdapterId, SandboxAdapter,
    WindowsNativeJailAdapter, WINDOWS_NATIVE_JAIL_ADAPTER_ID, WINDOWS_NATIVE_JAIL_BACKEND_APPROVED,
};

#[derive(Clone)]
pub struct SandboxAdapterRegistry {
    adapters: BTreeMap<AdapterId, Arc<dyn SandboxAdapter>>,
    default_adapter_id: AdapterId,
    docker_explicit_opt_in: bool,
    running_check: Option<Arc<SandboxCheckResult>>,
}

/// What a check of the sandboxes finds, for the registries that were given out before its end.
#[derive(Default)]
pub(crate) struct SandboxCheckResult {
    found: OnceLock<SandboxAdapterRegistry>,
    /// Set when the check ends, also when it was stopped and found nothing.
    ended: CancellationToken,
}

#[cfg(any(test, feature = "app-runtime"))]
impl SandboxCheckResult {
    pub(crate) fn publish(&self, found: SandboxAdapterRegistry) {
        let _ = self.found.set(found);
    }

    pub(crate) fn end(&self) {
        self.ended.cancel();
    }
}

impl SandboxAdapterRegistry {
    pub fn new(default_adapter_id: AdapterId) -> Self {
        Self {
            adapters: BTreeMap::new(),
            default_adapter_id,
            docker_explicit_opt_in: false,
            running_check: None,
        }
    }

    /// Until `check` publishes its result this registry knows only its own adapters, and `select`
    /// refuses every request that they do not serve by name. Afterwards the result takes its place.
    #[cfg(any(test, feature = "app-runtime"))]
    pub(crate) fn completed_by(mut self, check: Arc<SandboxCheckResult>) -> Self {
        self.running_check = Some(check);
        self
    }

    fn current(&self) -> &Self {
        self.running_check
            .as_ref()
            .and_then(|check| check.found.get())
            .unwrap_or(self)
    }

    /// Whether adapters can still be missing because the check of the sandboxes has no result.
    pub fn check_is_running(&self) -> bool {
        self.running_check
            .as_ref()
            .is_some_and(|check| check.found.get().is_none())
    }

    /// Waits for the end of the check. Returns at once without a check or after it.
    pub async fn check_ended(&self) {
        if let Some(check) = self.running_check.as_ref() {
            check.ended.cancelled().await;
        }
    }

    /// [`SandboxAdapterRegistry::get`] that waits for the check before it answers `None`.
    pub async fn get_after_check(&self, adapter_id: &AdapterId) -> Option<Arc<dyn SandboxAdapter>> {
        if let Some(adapter) = self.get(adapter_id) {
            return Some(adapter);
        }
        self.check_ended().await;
        self.get(adapter_id)
    }

    pub fn register(&mut self, adapter: Arc<dyn SandboxAdapter>) {
        let adapter_id = adapter.capabilities().adapter_id;
        if self.adapters.contains_key(&adapter_id) {
            panic!("duplicate sandbox adapter registration: {adapter_id}");
        }
        self.adapters.insert(adapter_id, adapter);
    }

    pub fn set_docker_explicit_opt_in(&mut self, opt_in: bool) {
        self.docker_explicit_opt_in = opt_in;
    }

    pub fn docker_explicit_opt_in(&self) -> bool {
        self.current().docker_explicit_opt_in
    }

    pub fn list(&self) -> Vec<AdapterCapabilities> {
        self.current()
            .adapters
            .values()
            .map(|adapter| registry_visible_capabilities(adapter.capabilities()))
            .collect()
    }

    pub fn get(&self, adapter_id: &AdapterId) -> Option<Arc<dyn SandboxAdapter>> {
        if adapter_id.as_str() == WINDOWS_NATIVE_JAIL_ADAPTER_ID
            && !WINDOWS_NATIVE_JAIL_BACKEND_APPROVED
        {
            return self
                .current()
                .adapters
                .contains_key(adapter_id)
                .then(|| Arc::new(WindowsNativeJailAdapter::unavailable_for_current_host()) as _);
        }
        self.current().adapters.get(adapter_id).cloned()
    }

    pub fn default(&self) -> Arc<dyn SandboxAdapter> {
        self.get(self.default_adapter_id()).unwrap_or_else(|| {
            panic!(
                "default sandbox adapter not registered: {}",
                self.default_adapter_id()
            )
        })
    }

    pub fn default_adapter_id(&self) -> &AdapterId {
        &self.current().default_adapter_id
    }
}

fn registry_visible_capabilities(capabilities: AdapterCapabilities) -> AdapterCapabilities {
    if capabilities.adapter_id.as_str() == WINDOWS_NATIVE_JAIL_ADAPTER_ID
        && !WINDOWS_NATIVE_JAIL_BACKEND_APPROVED
    {
        windows_native_jail_unavailable_capabilities()
    } else {
        capabilities
    }
}
