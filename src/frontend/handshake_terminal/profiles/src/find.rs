use std::path::PathBuf;

use handshake_dependencies::{locate, Places};

use crate::{Profile, Shell};

fn profile(name: &str, shell: Shell, program: PathBuf, args: &[&str]) -> Profile {
    Profile {
        name: name.to_owned(),
        shell,
        program,
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        env: Vec::new(),
        icon: None,
        color: None,
        marks_commands: true,
    }
}

/// The shells on this computer, wherever they are. Starts nothing.
pub fn installed() -> Vec<Profile> {
    found(&Places::of_this_computer(Vec::new()))
}

/// The shells on this computer that may be used. The first one is the usual one.
#[cfg(windows)]
pub(crate) fn found(places: &Places) -> Vec<Profile> {
    let folder = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let system = folder("SystemRoot").map(|root| root.join("System32"));
    let in_system = |file: &str| system.as_ref().map(|system| system.join(file)).filter(|file| file.is_file());
    let mut found = Vec::new();

    if let Some(program) = locate("pwsh", places).map(|pwsh| pwsh.file) {
        found.push(profile("PowerShell", Shell::PowerShell, program, &[]));
    }
    if let Some(program) = in_system("WindowsPowerShell\\v1.0\\powershell.exe") {
        found.push(profile("Windows PowerShell", Shell::PowerShell, program, &[]));
    }
    if let Some(program) = in_system("cmd.exe") {
        found.push(profile("Command Prompt", Shell::Cmd, program, &[]));
    }
    // The bash in `bin` of Git prepares the tools of Git. The one in `usr\bin`, which can also be on the PATH, does not.
    let of_git = || {
        let git = locate("git", places)?.file;
        git.ancestors().skip(2).take(2).map(|top| top.join("bin").join("bash.exe")).find(|file| file.is_file())
    };
    if let Some(program) = of_git().or_else(|| Some(locate("bash", places)?.file)) {
        found.push(profile("Git Bash", Shell::Bash, program, &["--login", "-i"]));
    }
    if let Some(program) = in_system("wsl.exe") {
        for name in distributions() {
            found.push(profile(&format!("{name} (WSL)"), Shell::Wsl, program.clone(), &["-d", &name]));
        }
    }
    found
}

/// The Linux distributions, as WSL itself registers them. Those of Docker have no shell for a person.
#[cfg(windows)]
fn distributions() -> Vec<String> {
    let Ok(root) = windows_registry::CURRENT_USER.open(r"Software\Microsoft\Windows\CurrentVersion\Lxss") else {
        return Vec::new();
    };
    let Ok(keys) = root.keys() else {
        return Vec::new();
    };
    let mut names: Vec<String> = keys
        .filter_map(|key| root.open(key).ok()?.get_string("DistributionName").ok())
        .filter(|name| !name.starts_with("docker-desktop"))
        .collect();
    names.sort();
    names
}

#[cfg(not(windows))]
pub(crate) fn found(places: &Places) -> Vec<Profile> {
    let at = |name: &str| locate(name, places).map(|located| located.file);
    let bash = at("bash").map(|program| profile("bash", Shell::Bash, program, &["-i"]));
    let others = ["zsh", "fish", "pwsh"].into_iter().filter_map(|name| {
        let shell = if name == "pwsh" { Shell::PowerShell } else { Shell::Other };
        Some(profile(name, shell, at(name)?, &[]))
    });
    bash.into_iter().chain(others).collect()
}
