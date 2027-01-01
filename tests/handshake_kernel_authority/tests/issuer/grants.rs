//! AC222-6: the registered capability is granted to nobody. The backend's own file is compiled here by itself: its only
//! other way in is the whole backend.

#[allow(dead_code)]
#[path = "../../../../src/backend/handshake_core/src/capabilities.rs"]
mod capabilities;

use capabilities::CapabilityRegistry;
use handshake_kernel_authority::CAPABILITY;

#[test]
fn no_grant_string_and_no_profile_holds_the_shell_capability() {
    let registry = CapabilityRegistry::new();
    assert!(registry.is_valid(CAPABILITY), "the capability is registered");

    let mut grants: Vec<String> = registry.ids().iter().chain(registry.axes()).cloned().collect();
    grants.extend(["device", "device.gpu", "device.gpu.shell", "*"].map(String::from));
    assert!(!registry.can_perform(CAPABILITY, &grants));
    for grant in &grants {
        assert!(!registry.can_perform(CAPABILITY, std::slice::from_ref(grant)), "{grant}");
    }
    for profile in [
        "Analyst",
        "CalendarSync",
        "ComfyUIWorker",
        "Coder",
        "Operator",
        "MemberEnrollment",
        "MemberEnrollmentAdministrator",
    ] {
        assert!(!registry.profile_can(profile, CAPABILITY).unwrap(), "{profile}");
    }
}
