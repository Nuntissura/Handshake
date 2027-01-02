use std::{path::Path, process::Command};
use supply_chain_checks::{refused_licences, sql_packages, vulnerabilities};

const TODAY: &str = "2027-01-01";

#[test]
fn no_lock_file_in_the_repository_holds_a_sql_package() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // Also the lock files that are not committed yet.
    let run = Command::new("git")
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", "*Cargo.lock"])
        .current_dir(&root)
        .output()
        .expect("git runs");
    assert!(run.status.success(), "git ls-files failed");
    let names = String::from_utf8(run.stdout).expect("paths are UTF-8");
    let mut seen = 0;
    let mut found = Vec::new();
    for name in names.split_terminator('\0').filter(|name| root.join(name).exists()) {
        seen += 1;
        let text = std::fs::read_to_string(root.join(name)).expect("lock file is readable");
        for package in sql_packages(&text).unwrap_or_else(|e| panic!("{name}: {e}")) {
            found.push(format!("{name}: {package}"));
        }
    }
    assert!(seen > 0, "no lock file found");
    assert!(found.is_empty(), "only SurrealDB is allowed:\n{}", found.join("\n"));
}

#[test]
fn sql_packages_are_refused_and_surrealdb_is_not() {
    let lock = |name: &str| format!("version = 4\n[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\n");
    for name in ["rusqlite", "libsqlite3-sys", "sqlx-core", "tokio-postgres", "duckdb", "diesel", "mysql_async", "pq-sys"] {
        assert_eq!(sql_packages(&lock(name)).unwrap(), [name]);
    }
    for name in ["surrealdb", "surrealdb-core", "surrealdb-rocksdb", "surrealdb-sql"] {
        assert!(sql_packages(&lock(name)).unwrap().is_empty(), "{name}");
    }
    assert!(sql_packages("").is_err());
}

fn serious(report: &str, excepted: &str) -> Result<Vec<String>, String> {
    vulnerabilities(report, excepted, TODAY).map(|found| found.serious.into_iter().collect())
}

/// A report as osv-scanner 1.7.0 writes it: the vector at the vulnerability, the number at the group.
fn report(max_severity: &str) -> String {
    format!(
        r#"{{"results":[{{"packages":[{{"package":{{"name":"demo","version":"1.0.0","ecosystem":"crates.io"}},
        "vulnerabilities":[{{"id":"GHSA-1","severity":[{{"type":"CVSS_V3","score":"CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"}}]}}],
        "groups":[{{"ids":["GHSA-1"],"aliases":["CVE-1","GHSA-1"],"max_severity":"{max_severity}"}}]}}]}}]}}"#
    )
}

fn exception(until: &str) -> String {
    format!("[[exception]]\npackage = \"demo\"\nadvisory = \"CVE-1\"\nreason = \"not reachable\"\nuntil = \"{until}\"\n")
}

#[test]
fn a_serious_or_unreadable_vulnerability_is_refused() {
    let judge = |severity: &str| serious(&report(severity), "").unwrap();
    assert_eq!(judge("9.8"), ["demo 1.0.0: CVE-1, GHSA-1 (CVSS 9.8)"]);
    assert_eq!(judge("7.0").len(), 1);
    for unreadable in ["", "-1.0", "NaN", "11", "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"] {
        assert_eq!(judge(unreadable), ["demo 1.0.0: CVE-1, GHSA-1 (severity cannot be read)"], "{unreadable}");
    }
    assert!(judge("6.9").is_empty());

    let ungrouped = report("1.0").replace("\"groups\"", "\"other\"");
    assert_eq!(serious(&ungrouped, "").unwrap().len(), 1);
    assert!(serious(r#"{"results":null}"#, "").unwrap().is_empty());
    assert!(serious("{}", "").is_err());
}

#[test]
fn a_notice_without_a_score_is_shown_and_not_refused() {
    let notice = |severity: &str, kind: &str| {
        let affected = format!(r#""id":"GHSA-1","affected":[{{"database_specific":{{"informational":"{kind}"}}}}],"#);
        vulnerabilities(&report(severity).replace("\"id\":\"GHSA-1\",", &affected), "", TODAY).unwrap()
    };
    for kind in ["unmaintained", "unsound"] {
        let found = notice("", kind);
        assert!(found.serious.is_empty(), "{kind}");
        assert_eq!(found.notices.len(), 1, "{kind}");
        assert_eq!(notice("7.5", kind).serious.len(), 1, "{kind}");
    }
    assert_eq!(notice("", "other").serious.len(), 1);
}

#[test]
fn an_exception_counts_until_its_end_date_and_only_when_complete() {
    let judge = |excepted: &str| serious(&report("9.8"), excepted);
    assert!(judge(&exception(TODAY)).unwrap().is_empty());
    assert_eq!(judge(&exception("2026-12-31")).unwrap(), ["demo 1.0.0: CVE-1, GHSA-1 (CVSS 9.8, exception ended on 2026-12-31)"]);
    assert_eq!(judge(&exception(TODAY).replace("demo", "other")).unwrap().len(), 1);
    for key in ["package", "advisory", "reason", "until"] {
        assert!(judge(&exception(TODAY).replace(key, "x")).is_err(), "{key}");
    }
    assert!(judge(&exception("31-12-2027")).is_err());
}

#[test]
fn a_licence_outside_the_list_is_refused() {
    let deny = "[licenses]\nallow = [\"MIT\", \"Apache-2.0\"]\n";
    let judge = |expression: &str| {
        let report = format!(r#"{{"files":[{{"path":"a.rs","detected_license_expression_spdx":{expression}}}]}}"#);
        refused_licences(&report, deny).unwrap()
    };
    assert!(judge("null").is_empty());
    assert!(judge("\"(MIT OR Apache-2.0)\"").is_empty());
    assert_eq!(judge("\"MIT AND GPL-3.0-only\""), ["GPL-3.0-only: a.rs"]);
    assert_eq!(judge("\"LicenseRef-scancode-unknown\"").len(), 1);
    assert!(refused_licences("{}", deny).is_err());

    // A licence for one package only.
    let deny = format!("{deny}[[licenses.exceptions]]\nallow = [\"bzip2-1.0.6\"]\ncrate = \"libbz2-rs-sys\"\n");
    let at = |path: &str| {
        let report = format!(r#"{{"files":[{{"path":"{path}","detected_license_expression_spdx":"bzip2-1.0.6"}}]}}"#);
        refused_licences(&report, &deny).unwrap()
    };
    assert!(at("vendor/libbz2-rs-sys/LICENSE").is_empty());
    assert_eq!(at("vendor/other/LICENSE"), ["bzip2-1.0.6: vendor/other/LICENSE"]);
}
