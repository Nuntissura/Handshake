//! MT-225 AC225-4 and AC225-10: the queries of the Flight Recorder over a fixed corpus, and the time
//! they take. The earlier DuckDB store writes `tests/fixtures/flight_recorder_query_corpus.json`
//! (with `FR_CORPUS_WRITE=1`); the store in SurrealDB has to give the same results. Both versions of
//! this file differ only in the store that `recorder()` opens.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use handshake_core::diagnostics::{DiagFilter, DiagnosticInput, DiagnosticsStore};
use handshake_core::flight_recorder::{
    EventFilter, FlightRecorder, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
};
use serde_json::{json, Value};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn recorder() -> Result<impl FlightRecorder + DiagnosticsStore, Box<dyn std::error::Error>> {
    use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
    Ok(SurrealFlightRecorder::new_for_test(7).await?)
}

const EVENT_IDS: u128 = 0x0198_0000_0000_7000_8000_0000_0000_0000;
const TRACE_IDS: u128 = 0x0198_0000_0000_7000_9000_0000_0000_0000;
const DIAGNOSTIC_IDS: u128 = 0x0198_0000_0000_7000_a000_0000_0000_0000;
const CORPUS_SIZE: u64 = 320;
const BASE_SECONDS: i64 = 1_784_200_000;

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 123_456_000).expect("fixture timestamp")
}

/// The `n`th recorded event. Ingest order differs from time order, two events share each
/// microsecond, and the ids fall while the ingest order rises.
fn corpus_event(n: u64) -> FlightRecorderEvent {
    let slot = (n * 7) % CORPUS_SIZE;
    let (event_type, payload) = match n % 6 {
        3 => (
            FlightRecorderEventType::System,
            json!({
                "event_family": "native_editor",
                "action": "document_saved",
                "editor_surface": if n % 12 == 3 { "rich_text" } else { "code" },
            }),
        ),
        4 => (
            FlightRecorderEventType::TerminalCommand,
            json!({
                "command": format!("echo {n}"), "session_id": format!("terminal-{}", n % 3),
                "cwd": null, "exit_code": 0, "duration_ms": n, "timed_out": false,
                "cancelled": false, "truncated_bytes": 0,
            }),
        ),
        5 => (
            FlightRecorderEventType::EditorEdit,
            json!({ "editor_surface": if n % 12 == 5 { "monaco" } else { "canvas" }, "ops": [] }),
        ),
        _ => (
            FlightRecorderEventType::System,
            json!({
                "component": "corpus",
                "message": if n % 17 == 0 { format!("cafe\u{301} {n}") } else { format!("event {n}") },
                "level": "info",
            }),
        ),
    };
    let actor = match n % 3 {
        0 => FlightRecorderActor::Human,
        1 => FlightRecorderActor::Agent,
        _ => FlightRecorderActor::System,
    };
    let mut event = FlightRecorderEvent::new(
        event_type,
        actor,
        Uuid::from_u128(TRACE_IDS + u128::from(n % 7)),
        payload,
    )
    .with_actor_id(format!("actor-{}", n % 5));
    event.event_id = Uuid::from_u128(EVENT_IDS + u128::from(10_000 - n));
    event.timestamp = at(BASE_SECONDS + (slot / 2) as i64);
    if n % 3 != 0 {
        event = event.with_job_id(format!("job-{}", n % 5));
    }
    if n % 2 == 0 {
        event = event.with_workflow_id(format!("workflow-{}", n % 4));
    }
    if n % 4 == 1 {
        event = event.with_model_id(format!("model-{}", n % 3));
    }
    if n % 2 == 1 {
        event = event.with_model_session_id(format!("session-{}", n % 6));
    }
    if n % 5 == 0 {
        event = event.with_activity_span(format!("activity-{}", n % 9));
    }
    if n % 3 == 1 {
        event = event.with_session_span(format!("span-{}", n % 8));
    }
    event.wsids = match n % 4 {
        0 => Vec::new(),
        1 => vec!["ws-a".to_owned()],
        2 => vec!["ws-b".to_owned()],
        _ => vec!["ws-a".to_owned(), "ws-b".to_owned()],
    };
    // Older than more than 200 other rows: a filter has to apply before the result window.
    if slot < 5 {
        event.actor_id = "rare-actor".to_owned();
        event.wsids = vec!["ws-rare".to_owned()];
    }
    event
}

fn filters() -> Vec<(String, EventFilter)> {
    let none = EventFilter::default;
    let text = |value: &str| Some(value.to_owned());
    let mut filters = vec![
        ("all".to_owned(), none()),
        ("trace".to_owned(), EventFilter { trace_id: Some(Uuid::from_u128(TRACE_IDS + 1)), ..none() }),
        ("event_id".to_owned(), EventFilter { event_id: Some(Uuid::from_u128(EVENT_IDS + 9_990)), ..none() }),
        ("job".to_owned(), EventFilter { job_id: text("job-1"), ..none() }),
        ("model_session".to_owned(), EventFilter { model_session_id: text("session-1"), ..none() }),
        ("from_to".to_owned(), EventFilter { from: Some(at(BASE_SECONDS + 20)), to: Some(at(BASE_SECONDS + 60)), ..none() }),
        ("actor".to_owned(), EventFilter { actor: text("agent"), ..none() }),
        ("actor_id".to_owned(), EventFilter { actor_id: text("actor-2"), ..none() }),
        ("actor_id_rare".to_owned(), EventFilter { actor_id: text("rare-actor"), ..none() }),
        ("wsid_rare".to_owned(), EventFilter { wsid: text("ws-rare"), ..none() }),
        ("combined".to_owned(), EventFilter {
            actor: text("human"), surface: text("rich_text"), event_type: text("system"),
            wsid: text("ws-a"), ..none()
        }),
    ];
    for wsid in ["ws-a", "ws-b"] {
        filters.push((format!("wsid_{wsid}"), EventFilter { wsid: text(wsid), ..none() }));
    }
    for surface in ["rich_text", "code", "monaco", "canvas", "terminal", "system"] {
        filters.push((format!("surface_{surface}"), EventFilter { surface: text(surface), ..none() }));
    }
    for event_type in ["system", "terminal_command", "editor_edit", "diagnostic"] {
        filters.push((format!("type_{event_type}"), EventFilter { event_type: text(event_type), ..none() }));
    }
    filters
}

/// A diagnostic event gets a new event id and time at every run; its trace is the diagnostic.
fn labels(events: &[FlightRecorderEvent]) -> Value {
    events
        .iter()
        .map(|event| {
            if event.event_type == FlightRecorderEventType::Diagnostic {
                format!("diagnostic:{}", event.trace_id)
            } else {
                event.event_id.to_string()
            }
        })
        .collect::<Vec<_>>()
        .into()
}

async fn record_corpus(recorder: &(impl FlightRecorder + DiagnosticsStore)) -> TestResult {
    for n in 0..CORPUS_SIZE {
        recorder.record_event(corpus_event(n)).await?;
    }
    for (index, surface) in ["monaco", "terminal", "system"].into_iter().enumerate() {
        let mut diagnostic = serde_json::from_value::<DiagnosticInput>(json!({
            "title": format!("diagnostic {surface}"), "message": "corpus diagnostic",
            "severity": "error", "source": "validator", "surface": surface, "wsid": "ws-a",
            "actor": "system", "link_confidence": "direct",
        }))?
        .into_diagnostic()?;
        diagnostic.id = Uuid::from_u128(DIAGNOSTIC_IDS + index as u128);
        recorder.record_diagnostic(diagnostic).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flight_recorder_queries_equal_the_earlier_store() -> TestResult {
    let recorder = recorder().await?;
    record_corpus(&recorder).await?;

    let mut observed = BTreeMap::<String, Value>::new();
    for (label, filter) in filters() {
        let events = recorder.list_events(filter).await?;
        if label == "trace" || label == "actor_id_rare" {
            observed.insert(format!("rows_{label}"), serde_json::to_value(&events)?);
        }
        observed.insert(label, labels(&events));
    }
    for session in ["session-1", "span-1"] {
        let all = recorder.list_session_scoped_events(session, None, None).await?;
        observed.insert(format!("session_{session}"), labels(&all));
        let window = recorder
            .list_session_scoped_events(session, Some(at(BASE_SECONDS + 20)), Some(at(BASE_SECONDS + 60)))
            .await?;
        observed.insert(format!("session_window_{session}"), labels(&window));
    }

    let mut problems: Vec<String> = recorder
        .list_problems(DiagFilter::default())
        .await?
        .into_iter()
        .map(|problem| format!("{} {}", problem.fingerprint, problem.count))
        .collect();
    problems.sort();
    observed.insert("problems".to_owned(), problems.into());
    let mut diagnostics: Vec<String> = recorder
        .list_diagnostics(DiagFilter::default())
        .await?
        .into_iter()
        .map(|found| format!("{} {} {}", found.id, found.surface.as_str(), found.title))
        .collect();
    diagnostics.sort();
    observed.insert("diagnostics".to_owned(), diagnostics.into());
    let found = recorder.get_diagnostic(Uuid::from_u128(DIAGNOSTIC_IDS + 1)).await?;
    observed.insert("diagnostic_by_id".to_owned(), json!([found.title, found.fingerprint]));

    observed.insert(
        "workspace_deleted_count".to_owned(),
        recorder.delete_workspace_events("ws-b").await?.into(),
    );
    observed.insert(
        "after_workspace_delete".to_owned(),
        labels(&recorder.list_events(EventFilter::default()).await?),
    );

    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/flight_recorder_query_corpus.json");
    if std::env::var_os("FR_CORPUS_WRITE").is_some() {
        std::fs::write(&path, serde_json::to_string_pretty(&observed)?)?;
        return Ok(());
    }
    let expected: BTreeMap<String, Value> = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
    let differing: Vec<&String> = observed
        .keys()
        .chain(expected.keys())
        .filter(|key| observed.get(*key) != expected.get(*key))
        .collect();
    for key in &differing {
        eprintln!("{key}\n  expected {:?}\n  observed {:?}", expected.get(*key), observed.get(*key));
    }
    assert!(differing.is_empty(), "results differ from the earlier store: {differing:?}");
    Ok(())
}

fn percentiles(mut samples: Vec<Duration>) -> String {
    samples.sort();
    let at = |percent: usize| samples[(samples.len() - 1) * percent / 100];
    format!("p50 {:?} p95 {:?} max {:?}", at(50), at(95), at(100))
}

/// AC225-10. `FR_TIMING_EVENTS` sets the number of stored events (default 20000). Half of them are
/// older than the retention window. Run alone, in a release build, on an idle host.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "timing; run by name"]
async fn flight_recorder_timing() -> TestResult {
    let total: u64 = match std::env::var("FR_TIMING_EVENTS") {
        Ok(value) => value.parse()?,
        Err(_) => 20_000,
    };
    let recorder = recorder().await?;
    let now = Utc::now();
    let mut record = Vec::new();
    let ingest = Instant::now();
    for n in 0..total {
        let mut event = corpus_event(n % CORPUS_SIZE);
        event.event_id = Uuid::now_v7();
        event.timestamp = now - chrono::Duration::seconds(((n * 7) % total) as i64 * 14 * 86_400 / total as i64);
        let started = Instant::now();
        recorder.record_event(event).await?;
        record.push(started.elapsed());
        // A read waits for what was recorded before it: the queue of a store has a bound.
        if n % 5_000 == 4_999 {
            recorder.list_events(EventFilter::default()).await?;
        }
    }
    // A read returns when what was recorded before it is readable.
    recorder.list_events(EventFilter::default()).await?;
    let ingest = ingest.elapsed();
    println!("record_event of {total}: {}", percentiles(record));
    println!("all readable after {ingest:?}, {:.0} events/s", total as f64 / ingest.as_secs_f64());

    for (label, mut filter) in filters() {
        // The corpus window lies in the past of these events.
        if filter.from.is_some() {
            filter.from = Some(now - chrono::Duration::days(3));
            filter.to = Some(now - chrono::Duration::days(2));
        }
        let mut samples = Vec::new();
        for _ in 0..40 {
            let started = Instant::now();
            recorder.list_events(filter.clone()).await?;
            samples.push(started.elapsed());
        }
        println!("list_events {label}: {}", percentiles(samples));
    }

    // The purge runs while events are recorded and read: the longest wait of each is what it costs
    // them. Its own duration is only reported.
    let finished = std::sync::atomic::AtomicBool::new(false);
    let purge = async {
        let started = Instant::now();
        let purged = recorder.enforce_retention().await;
        finished.store(true, std::sync::atomic::Ordering::SeqCst);
        (purged, started.elapsed())
    };
    let probe = async {
        let (mut records, mut reads) = (Vec::new(), Vec::new());
        loop {
            let mut event = corpus_event(0);
            event.event_id = Uuid::now_v7();
            event.timestamp = Utc::now();
            let started = Instant::now();
            recorder.record_event(event).await?;
            records.push(started.elapsed());
            let started = Instant::now();
            recorder.list_events(EventFilter::default()).await?;
            reads.push(started.elapsed());
            if finished.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok::<_, Box<dyn std::error::Error>>((records, reads))
    };
    let ((purged, took), waited) = tokio::join!(purge, probe);
    let (records, reads) = waited?;
    println!("retention purge of {} rows: {took:?}", purged?);
    println!("record_event during the purge: {}", percentiles(records));
    println!("list_events during the purge: {}", percentiles(reads));
    Ok(())
}
