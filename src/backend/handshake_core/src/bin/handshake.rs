use std::{
    env,
    path::PathBuf,
    process::ExitCode,
};

use handshake_program_environment::Reader;
use handshake_core::kernel::mechanical_contract_generation::{
    command_receipt_slug, write_current_candidate_command_receipt,
    CurrentCandidateCommandReceiptInputV1,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(1)
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1).collect::<Vec<String>>();
    if args.len() >= 3 && args[0] == "command" && args[1] == "receipt" && args[2] == "run" {
        args.drain(0..3);
        return run_command_receipt(&args);
    }
    Err(usage())
}

fn run_command_receipt(args: &[String]) -> Result<(), String> {
    let options = CommandReceiptOptions::parse(args)?;
    let output = shell_command_output(&options.command_line, &options.workdir)?;
    let actual_exit_code = output.status.code().unwrap_or(1);
    let candidate_sha = options
        .candidate_sha
        .unwrap_or_else(|| git_head_sha(&options.workdir).unwrap_or_else(|| "unknown".to_string()));
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let slug = options
        .slug
        .clone()
        .unwrap_or_else(|| command_receipt_slug(&options.command_line));
    let blocker_refs = if actual_exit_code == options.expected_exit_code {
        Vec::new()
    } else {
        vec![format!(
            "blocker://current-candidate-command/{slug}/exit-code-{actual_exit_code}"
        )]
    };

    let result = write_current_candidate_command_receipt(
        CurrentCandidateCommandReceiptInputV1 {
            command_line: options.command_line,
            workdir: options.workdir.to_string_lossy().into_owned(),
            candidate_sha,
            expected_exit_code: options.expected_exit_code,
            actual_exit_code,
            stdout,
            stderr,
            blocker_refs,
            projection_refs: options.projection_refs,
            slug: options.slug,
        },
        options.artifact_root,
    )
    .map_err(|error| format!("command receipt write failed: {error:?}"))?;

    println!(
        "{}",
        serde_json::to_string_pretty(&result.receipt).map_err(|error| error.to_string())?
    );
    // Propagate the wrapped command's actual exit code so just recipes and CI
    // do not silently treat a failing wrapped command as success. The receipt
    // and blocker artifacts are already on disk above.
    if actual_exit_code != options.expected_exit_code {
        std::process::exit(actual_exit_code);
    }
    Ok(())
}

struct CommandReceiptOptions {
    command_line: String,
    workdir: PathBuf,
    candidate_sha: Option<String>,
    expected_exit_code: i32,
    artifact_root: PathBuf,
    projection_refs: Vec<String>,
    slug: Option<String>,
}

impl CommandReceiptOptions {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut command_line = None;
        let mut workdir = env::current_dir().map_err(|error| error.to_string())?;
        let mut candidate_sha = None;
        let mut expected_exit_code = 0;
        let mut artifact_root =
            PathBuf::from("../Handshake_Artifacts/handshake-product/command-receipts");
        let mut projection_refs = Vec::new();
        let mut slug: Option<String> = None;

        let mut index = 0;
        while index < args.len() {
            let key = args[index].as_str();
            let value = args
                .get(index + 1)
                .ok_or_else(|| format!("missing value for {key}"))?;
            match key {
                "--command-line" => command_line = Some(value.clone()),
                "--workdir" => workdir = PathBuf::from(value),
                "--candidate-sha" => candidate_sha = Some(value.clone()),
                "--expected-exit-code" => {
                    expected_exit_code = value
                        .parse::<i32>()
                        .map_err(|_| "--expected-exit-code must be an integer".to_string())?
                }
                "--artifact-root" => artifact_root = PathBuf::from(value),
                "--projection-ref" => projection_refs.push(value.clone()),
                "--slug" => slug = Some(value.clone()),
                _ => return Err(format!("unknown option {key}\n{}", usage())),
            }
            index += 2;
        }

        let command_line = command_line
            .ok_or_else(|| "missing --command-line for command receipt run".to_string())?;
        if projection_refs.is_empty() {
            let projection_slug = slug
                .clone()
                .unwrap_or_else(|| command_receipt_slug(&command_line));
            projection_refs.push(format!(
                "projection://current-candidate-command/{projection_slug}"
            ));
        }

        Ok(Self {
            command_line,
            workdir,
            candidate_sha,
            expected_exit_code,
            artifact_root,
            projection_refs,
            slug,
        })
    }
}

/// The caller says with these where and how a build runs, and a receipt is most often about a build.
const FOR_BUILDS: [&str; 6] = [
    "CARGO_HOME", "CARGO_TARGET_DIR", "CARGO_BUILD_JOBS", "CARGO_INCREMENTAL", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN",
];

fn shell_command_output(
    command_line: &str,
    workdir: &PathBuf,
) -> Result<std::process::Output, String> {
    let (shell, option) = if cfg!(windows) { ("cmd", "/C") } else { ("sh", "-c") };
    handshake_program_environment::command(shell, Reader::Person, &FOR_BUILDS)
        .map_err(|error| format!("failed to execute command receipt command: {error}"))?
        .args([option, command_line])
        .current_dir(workdir)
        .output()
        .map_err(|error| format!("failed to execute command receipt command: {error}"))
}

fn git_head_sha(workdir: &PathBuf) -> Option<String> {
    let output = handshake_program_environment::command("git", Reader::Model, &[])
        .ok()?
        .arg("-C")
        .arg(workdir)
        .arg("rev-parse")
        .arg("HEAD")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

fn usage() -> String {
    "usage: handshake command receipt run --command-line COMMAND [--workdir PATH] [--expected-exit-code N] [--artifact-root PATH] [--slug SLUG]".to_string()
}
