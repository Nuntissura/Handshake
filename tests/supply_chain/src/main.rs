//! Judges a scanner report in CI and ends with an error when something in it is refused:
//! `vulnerabilities <osv-scanner report> <today>` or `licences <ScanCode report>`.
use std::{fs, path::Path, process::ExitCode};
use supply_chain_checks::{refused_licences, vulnerabilities};

fn judge() -> Result<Vec<String>, String> {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |path: &Path| fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()));
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match arguments.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["vulnerabilities", report, today] => {
            let excepted = read(&here.join("vulnerability_exceptions.toml"))?;
            let found = vulnerabilities(&read(Path::new(report))?, &excepted, today)?;
            for line in &found.notices {
                println!("::notice::{line} (unmaintained or unsound)");
            }
            Ok(found.serious.into_iter().collect())
        }
        ["licences", report] => refused_licences(&read(Path::new(report))?, &read(&here.join("../../deny.toml"))?),
        _ => Err("use: vulnerabilities <report> <today> | licences <report>".into()),
    }
}

fn main() -> ExitCode {
    let refused = match judge() {
        Ok(refused) => refused,
        Err(error) => vec![error],
    };
    for line in &refused {
        println!("::error::{line}");
    }
    println!("refused: {}", refused.len());
    if refused.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
