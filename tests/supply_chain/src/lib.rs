//! The rules for packages from outside: no SQL database, no serious known vulnerability, no licence that
//! `deny.toml` does not allow. `main.rs` applies the last two to the scanner reports in CI.
use serde_json::Value;
use std::collections::BTreeSet;

/// SurrealDB is the only database. Every package with one of these in its name is refused.
const SQL_PARTS: [&str; 4] = ["sql", "postgres", "duckdb", "diesel"];
/// SQL databases and their clients whose name does not show it.
const SQL_NAMES: [&str; 14] = [
    "chdb", "clickhouse", "datafusion", "firebird", "ibm_db", "limbo", "odbc-api", "odbc-sys", "oracle", "pq-sys",
    "rsfbclient", "sea-orm", "tiberius", "turso",
];

/// The SQL packages in the text of a Cargo.lock.
pub fn sql_packages(lock: &str) -> Result<Vec<String>, String> {
    let lock: toml::Table = lock.parse().map_err(|e| format!("unreadable lock file: {e}"))?;
    // A lock file that names no package at all is not one.
    let packages = lock.get("package").and_then(|p| p.as_array()).ok_or("lock file without packages")?;
    let mut found = Vec::new();
    for package in packages {
        let name = package.get("name").and_then(|n| n.as_str()).ok_or("package without a name")?;
        // The query language of SurrealDB itself, a part of it since 3.3.
        if name == "surrealdb-sql" {
            continue;
        }
        if SQL_PARTS.iter().any(|part| name.contains(part)) || SQL_NAMES.contains(&name) {
            found.push(name.to_string());
        }
    }
    Ok(found)
}

struct Exception {
    package: String,
    advisory: String,
    until: String,
}

fn is_date(text: &str) -> bool {
    text.len() == 10
        && text.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() })
}

fn exceptions(text: &str) -> Result<Vec<Exception>, String> {
    let file: toml::Table = text.parse().map_err(|e| format!("unreadable exceptions: {e}"))?;
    if let Some(other) = file.keys().find(|key| *key != "exception") {
        return Err(format!("unknown entry in the exceptions: {other}"));
    }
    let Some(entries) = file.get("exception") else { return Ok(Vec::new()) };
    let entries = entries.as_array().ok_or("exceptions are written as [[exception]]")?;
    entries
        .iter()
        .map(|entry| {
            let value = |key: &str| match entry.get(key).and_then(|v| v.as_str()).map(str::trim) {
                Some(text) if !text.is_empty() => Ok(text.to_string()),
                _ => Err(format!("an exception has no {key}")),
            };
            value("reason")?;
            let until = value("until")?;
            if !is_date(&until) {
                return Err(format!("the end date of an exception is not YYYY-MM-DD: {until}"));
            }
            Ok(Exception { package: value("package")?, advisory: value("advisory")?, until })
        })
        .collect()
}

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map_or(&[], Vec::as_slice)
}

/// RustSec calls an advisory "unmaintained" or "unsound" when it is a notice and not a vulnerability.
fn is_notice(vulnerability: &Value) -> bool {
    list(vulnerability, "affected")
        .iter()
        .any(|affected| matches!(affected["database_specific"]["informational"].as_str(), Some("unmaintained" | "unsound")))
}

#[derive(Debug, Default)]
pub struct Vulnerabilities {
    /// These stop a release: CVSS 7.0 or more, or a severity that cannot be read.
    pub serious: BTreeSet<String>,
    /// Notices without a score. They are shown and stop nothing.
    pub notices: BTreeSet<String>,
}

/// Judges an osv-scanner JSON report. The scanner has already turned the CVSS vectors into the number in
/// `max_severity`.
pub fn vulnerabilities(report: &str, excepted: &str, today: &str) -> Result<Vulnerabilities, String> {
    if !is_date(today) {
        return Err(format!("today is not YYYY-MM-DD: {today}"));
    }
    let excepted = exceptions(excepted)?;
    let report: Value = serde_json::from_str(report).map_err(|e| format!("unreadable report: {e}"))?;
    // The scanner writes null when it found nothing.
    match report.get("results") {
        Some(Value::Array(_) | Value::Null) => {}
        _ => return Err("this is no osv-scanner report".into()),
    }
    let mut found = Vulnerabilities::default();
    for package in list(&report, "results").iter().flat_map(|source| list(source, "packages")) {
        let name = package["package"]["name"].as_str().unwrap_or("?");
        let version = package["package"]["version"].as_str().unwrap_or("?");
        let mut grouped = BTreeSet::new();
        let mut judge = |ids: Vec<&str>, severity: &str| {
            let notice = list(package, "vulnerabilities")
                .iter()
                .any(|v| v["id"].as_str().is_some_and(|id| ids.contains(&id)) && is_notice(v));
            if severity.is_empty() && notice {
                found.notices.insert(format!("{name} {version}: {}", ids.join(", ")));
                return;
            }
            let severity = match severity.parse::<f64>() {
                Ok(score) if (0.0..7.0).contains(&score) => return,
                Ok(score) if (7.0..=10.0).contains(&score) => format!("CVSS {score:.1}"),
                _ => "severity cannot be read".to_string(),
            };
            let exception = excepted.iter().find(|e| e.package == name && ids.contains(&e.advisory.as_str()));
            let expired = match exception {
                Some(exception) if today <= exception.until.as_str() => return,
                Some(exception) => format!(", exception ended on {}", exception.until),
                None => String::new(),
            };
            found.serious.insert(format!("{name} {version}: {} ({severity}{expired})", ids.join(", ")));
        };
        for group in list(package, "groups") {
            // `aliases` repeats the ids and adds the other numbers of the same vulnerability.
            let ids: BTreeSet<&str> =
                list(group, "ids").iter().chain(list(group, "aliases")).filter_map(Value::as_str).collect();
            grouped.extend(ids.iter().copied());
            judge(ids.into_iter().collect(), group["max_severity"].as_str().unwrap_or(""));
        }
        for vulnerability in list(package, "vulnerabilities") {
            let id = vulnerability["id"].as_str().unwrap_or("?");
            if !grouped.contains(id) {
                judge(vec![id], "");
            }
        }
    }
    Ok(found)
}

/// The licences in a ScanCode JSON report that `deny.toml` does not allow, each with the files that carry it.
/// An unknown licence is not on the list either. Every part of "A OR B" must be allowed. A licence that `deny.toml`
/// allows for one package only passes in a folder with the name of that package, and nowhere else.
pub fn refused_licences(report: &str, deny: &str) -> Result<Vec<String>, String> {
    let deny: toml::Table = deny.parse().map_err(|e| format!("unreadable deny.toml: {e}"))?;
    let allowed = deny.get("licenses").and_then(|l| l.get("allow")).and_then(|a| a.as_array());
    let allowed: BTreeSet<&str> = allowed.ok_or("deny.toml allows no licence")?.iter().filter_map(|l| l.as_str()).collect();
    let exceptions = deny["licenses"].get("exceptions").and_then(|e| e.as_array());
    let exceptions: BTreeSet<(&str, &str)> = exceptions
        .into_iter()
        .flatten()
        .filter_map(|e| Some((e.get("crate")?.as_str()?.split('@').next()?, e.get("allow")?.as_array()?)))
        .flat_map(|(package, allow)| allow.iter().filter_map(move |l| Some((package, l.as_str()?))))
        .collect();
    let report: Value = serde_json::from_str(report).map_err(|e| format!("unreadable report: {e}"))?;
    let files = report["files"].as_array().ok_or("this is no ScanCode report")?;
    let mut found = BTreeSet::new();
    for file in files {
        let expression = file["detected_license_expression_spdx"].as_str().unwrap_or("");
        let path = file["path"].as_str().unwrap_or("?");
        let excepted = |licence: &str| path.split('/').any(|folder| exceptions.contains(&(folder, licence)));
        for licence in expression.split(|c: char| c.is_whitespace() || c == '(' || c == ')') {
            if !matches!(licence, "" | "AND" | "OR" | "WITH") && !allowed.contains(licence) && !excepted(licence) {
                found.insert(format!("{licence}: {path}"));
            }
        }
    }
    Ok(found.into_iter().collect())
}
