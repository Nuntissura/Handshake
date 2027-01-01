use std::path::{Path, PathBuf};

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

fn on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    // A relative entry would depend on the folder this app happens to run in.
    std::env::split_paths(&path)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(program))
        .find(|file| exists(file))
}

fn exists(file: &Path) -> bool {
    file.is_file()
}

/// The shells on this computer. Starts nothing.
#[cfg(windows)]
pub fn installed() -> Vec<Profile> {
    let folder = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let system = folder("SystemRoot").map(|root| root.join("System32"));
    let programs = folder("ProgramFiles");
    let in_system = |file: &str| system.as_ref().map(|system| system.join(file)).filter(|file| exists(file));
    let mut found = Vec::new();

    let pwsh = programs.as_ref().map(|programs| programs.join("PowerShell").join("7").join("pwsh.exe"));
    if let Some(program) = pwsh.filter(|file| exists(file)).or_else(|| on_path("pwsh.exe")) {
        found.push(profile("PowerShell", Shell::PowerShell, program, &[]));
    }
    if let Some(program) = in_system("WindowsPowerShell\\v1.0\\powershell.exe") {
        found.push(profile("Windows PowerShell", Shell::PowerShell, program, &[]));
    }
    if let Some(program) = in_system("cmd.exe") {
        found.push(profile("Command Prompt", Shell::Cmd, program, &[]));
    }
    // Not bash.exe from PATH: in System32 that is the one of WSL.
    let beside_git = on_path("git.exe").and_then(|git| Some(git.parent()?.parent()?.to_path_buf()));
    let user = folder("LOCALAPPDATA").map(|local| local.join("Programs").join("Git"));
    let git = [programs.map(|programs| programs.join("Git")), user, beside_git];
    if let Some(program) =
        git.into_iter().flatten().map(|git| git.join("bin").join("bash.exe")).find(|file| exists(file))
    {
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
pub fn installed() -> Vec<Profile> {
    let bash = on_path("bash").map(|program| profile("bash", Shell::Bash, program, &["-i"]));
    let others = ["zsh", "fish", "pwsh"].into_iter().filter_map(|name| {
        let shell = if name == "pwsh" { Shell::PowerShell } else { Shell::Other };
        Some(profile(name, shell, on_path(name)?, &[]))
    });
    bash.into_iter().chain(others).collect()
}
