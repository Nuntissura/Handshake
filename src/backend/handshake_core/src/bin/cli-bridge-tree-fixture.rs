//! `cli-bridge-tree-fixture`: test-only process tree for the official CLI bridge
//! auxiliary-runner reap proof
//! (`auxiliary_auth_status_nonzero_tree_is_reaped_and_pipe_canaries_are_bounded`).
//!
//! `child` mode re-executes this same image in `grandchild` mode with inherited stdout and
//! stderr, waits up to 3 s for the grandchild's readiness file, prints the child canaries and
//! exits 23. `grandchild` mode prints the grandchild canaries, writes its pid to the readiness
//! file and sleeps 60 s while holding the inherited pipes, so only the bridge's Job-tree reap
//! can end it before the runner's pipe cleanup deadline.
//!
//! The grandchild re-executes the pinned image because the attached AppContainer grants
//! execute only on the pinned executable. The readiness path comes from `NO_COLOR` (the only
//! explicit environment name the bridge forwards) and must lie inside the launch's ReadWrite
//! working-directory bind. Dependency-free; built only with the `test-utils` feature.
//!
//! `review` mode is the official-CLI fixture for the AC9 genuine role runtime (CG-27): the test
//! runner's `HANDSHAKE_OFFICIAL_CLI_CONFIG_PATH` names a `claude_code` config whose
//! `args_template` is `["review", "--model", "{model}", "{prompt}"]` and whose `output_format`
//! is `raw_text`. It prints one fixed review line naming the model and the prompt length and
//! exits 0; it reads no credential and makes no network call.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("child") => child(),
        Some("grandchild") => grandchild(),
        Some("review") => review(),
        _ => {
            eprintln!("usage: cli-bridge-tree-fixture child|grandchild|review --model <model> <prompt>");
            std::process::exit(2);
        }
    }
}

fn child() {
    let grandchild = std::process::Command::new(
        std::env::current_exe().expect("current fixture executable"),
    )
    .arg("grandchild")
    .spawn()
    .expect("spawn pipe-holding grandchild");
    let ready_path = std::env::var_os("NO_COLOR").expect("readiness path in NO_COLOR");
    let deadline = Instant::now() + Duration::from_secs(3);
    while !Path::new(&ready_path).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        Path::new(&ready_path).exists(),
        "grandchild {} did not confirm inherited stdout/stderr pipes",
        grandchild.id()
    );
    println!("CHILD_STDOUT_CREDENTIAL_CANARY");
    eprintln!("CHILD_STDERR_CREDENTIAL_CANARY");
    std::io::stdout().flush().expect("flush child stdout");
    std::io::stderr().flush().expect("flush child stderr");
    std::process::exit(23);
}

fn grandchild() {
    println!("GRANDCHILD_STDOUT_CREDENTIAL_CANARY");
    eprintln!("GRANDCHILD_STDERR_CREDENTIAL_CANARY");
    std::io::stdout().flush().expect("flush grandchild stdout");
    std::io::stderr().flush().expect("flush grandchild stderr");
    let ready_path = std::env::var_os("NO_COLOR").expect("readiness path in NO_COLOR");
    std::fs::write(&ready_path, std::process::id().to_string())
        .expect("record pipe-holding grandchild pid");
    std::thread::sleep(Duration::from_secs(60));
}

fn review() {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let (model, prompt) = match args.as_slice() {
        [flag, model, prompt] if flag == "--model" => (model.as_str(), prompt.as_str()),
        _ => {
            eprintln!("review mode expects --model <model> <prompt>");
            std::process::exit(2);
        }
    };
    println!(
        "Fixture review by {model}: inspected a {} byte persisted artifact prompt; no independent finding is asserted by this fixture.",
        prompt.len()
    );
    std::io::stdout().flush().expect("flush review stdout");
}
