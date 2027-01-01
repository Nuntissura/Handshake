use crate::sandbox::{
    AdapterCapabilities, AdapterId, GpuPassthrough, IsolationStrength, IsolationTier,
    ThroughputClass, WINDOWS_NATIVE_JAIL_ADAPTER_ID,
};

pub fn windows_native_jail_target_capabilities() -> AdapterCapabilities {
    AdapterCapabilities {
        adapter_id: AdapterId::new(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
        runtime_available: false,
        filesystem_isolation_strength: IsolationStrength::VeryStrong,
        network_isolation_strength: IsolationStrength::Strong,
        // MT-046: WindowsNativeJailAdapter ships ZERO GPU plumbing (no D3D/DirectX/CUDA/
        // adapter-LUID code in windows_native_jail/). Declaring VendorAgnostic here was an
        // overclaim that violated the spec 3.5.4/3.6 truthful-declaration requirement and made
        // selection.rs (capability_satisfied / VendorAgnosticGpu) falsely match a GPU-required
        // job to this adapter, spawning it with no GPU access. Declare `None` until real GPU
        // passthrough is implemented. runtime_capabilities() inherits this value via struct update.
        gpu_passthrough: GpuPassthrough::None,
        stdio_throughput_class: ThroughputClass::Medium,
        win32_native_fidelity: true,
        cross_machine_portable: false,
        isolation_tier: IsolationTier::Tier1Container,
        requires_nested_virt: false,
        supports_snapshot: false,
        supports_persistent_exec: false,
        supports_warm_agent: false,
        supports_live_token_stream: false,
    }
}

pub fn windows_native_jail_unavailable_capabilities() -> AdapterCapabilities {
    AdapterCapabilities {
        adapter_id: AdapterId::new(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
        runtime_available: false,
        filesystem_isolation_strength: IsolationStrength::Weak,
        network_isolation_strength: IsolationStrength::Weak,
        gpu_passthrough: GpuPassthrough::None,
        stdio_throughput_class: ThroughputClass::Low,
        win32_native_fidelity: false,
        cross_machine_portable: false,
        isolation_tier: IsolationTier::Tier1Container,
        requires_nested_virt: false,
        supports_snapshot: false,
        supports_persistent_exec: false,
        supports_warm_agent: false,
        supports_live_token_stream: false,
    }
}

pub fn windows_native_jail_runtime_capabilities() -> AdapterCapabilities {
    AdapterCapabilities {
        runtime_available: true,
        ..windows_native_jail_target_capabilities()
    }
}
