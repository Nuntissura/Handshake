//! What a model can see and do over the steering connection.

use crate::host::Host;

/// PROT-053, 076, 077, 078, 079, through the program's own steering adapter (`src/model.rs`).
#[test]
fn a_model_needs_the_token_sees_no_password_and_loses_all_at_sign_out() {
    let wrong = Host::start("model", &[]).finish(90).problems(0);
    assert!(wrong.is_empty(), "{wrong:#?}");
}
