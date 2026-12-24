//! WP-KERNEL-012 MT-100: a person's terminal over the production routes, with a real shell.

mod account_session_support;
mod atelier_surreal_support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use account_session_support::AccountFixture;
use async_trait::async_trait;
use atelier_surreal_support::AtelierSurrealHarness;
use base64::Engine as _;
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::diagnostics::{DiagFilter, Diagnostic, DiagnosticsStore, ProblemGroup};
use handshake_core::flight_recorder::{
    EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError,
};
use handshake_core::llm::DisabledLlmClient;
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use handshake_core::AppState;
use serde_json::{json, Value};

#[derive(Default)]
struct NoopRecorder;

#[async_trait]
impl FlightRecorder for NoopRecorder {
    async fn record_event(&self, _event: FlightRecorderEvent) -> Result<(), RecorderError> {
        Ok(())
    }
    async fn enforce_retention(&self) -> Result<u64, RecorderError> {
        Ok(0)
    }
    async fn list_events(
        &self,
        _filter: EventFilter,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl DiagnosticsStore for NoopRecorder {
    async fn record_diagnostic(
        &self,
        _diag: Diagnostic,
    ) -> Result<(), handshake_core::storage::StorageError> {
        Ok(())
    }
    async fn list_problems(
        &self,
        _filter: DiagFilter,
    ) -> Result<Vec<ProblemGroup>, handshake_core::storage::StorageError> {
        Ok(Vec::new())
    }
    async fn get_diagnostic(
        &self,
        _id: uuid::Uuid,
    ) -> Result<Diagnostic, handshake_core::storage::StorageError> {
        Err(handshake_core::storage::StorageError::NotFound(
            "diagnostic",
        ))
    }
    async fn list_diagnostics(
        &self,
        _filter: DiagFilter,
    ) -> Result<Vec<Diagnostic>, handshake_core::storage::StorageError> {
        Ok(Vec::new())
    }
}

struct Terminal {
    url: String,
    client: reqwest::Client,
    seen: String,
    next: u64,
}

impl Terminal {
    async fn type_text(&self, text: &str) {
        let response = self
            .client
            .post(format!("{}/input", self.url))
            .json(&json!({ "text": text }))
            .send()
            .await
            .expect("send keys");
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    }

    async fn read_until(&mut self, wanted: &str) {
        let start = Instant::now();
        while !self.seen.contains(wanted) {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "the terminal never showed {wanted:?}; it showed {:?}",
                self.seen
            );
            let answer: Value = self
                .client
                .get(format!(
                    "{}/output?since={}&wait_ms=1000",
                    self.url, self.next
                ))
                .send()
                .await
                .expect("read output")
                .json()
                .await
                .expect("output answer");
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(answer["data"].as_str().expect("output data"))
                .expect("output base64");
            self.seen.push_str(&String::from_utf8_lossy(&bytes));
            self.next = answer["next"].as_u64().expect("output offset");
        }
    }
}

#[cfg(windows)]
fn running(pid: u32) -> bool {
    let list = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .expect("tasklist");
    String::from_utf8_lossy(&list.stdout).contains(&pid.to_string())
}

/// A person opens a terminal in the workspace folder, sees what a command prints, stops a command
/// that is still running, and closes the terminal; a program they started there ends with it.
/// Without their login there is no terminal.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_person_uses_a_terminal_and_closing_it_leaves_no_program() {
    let harness = AtelierSurrealHarness::create().await;
    let owner = AccountFixture::install(&harness.storage).await;
    let recorder = Arc::new(NoopRecorder);
    let state = AppState {
        storage: harness.database.clone(),
        surreal: harness.storage.clone(),
        flight_recorder: recorder.clone(),
        diagnostics: recorder,
        llm_client: Arc::new(DisabledLlmClient::new(
            "no-model".to_owned(),
            "this test uses no model".to_owned(),
        )),
        capability_registry: Arc::new(CapabilityRegistry::new()),
        session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
    };
    let workspace = owner.create_workspace(&state).await;
    let folder = tempfile::tempdir().expect("workspace folder");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let base = format!(
        "http://{}/workspaces/{workspace}/terminals",
        listener.local_addr().expect("listener address")
    );
    let router = handshake_core::api::terminal::routes(state);
    let server = tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });
    let asked = json!({"cwd": folder.path(), "rows": 30, "cols": 120});

    let without_login = reqwest::Client::new()
        .post(&base)
        .json(&asked)
        .send()
        .await
        .expect("open without login");
    assert!(without_login.status().is_client_error());

    let client = owner.client();
    let opened = client
        .post(&base)
        .json(&asked)
        .send()
        .await
        .expect("open terminal");
    assert_eq!(opened.status(), reqwest::StatusCode::CREATED);
    let opened: Value = opened.json().await.expect("open answer");
    let mut terminal = Terminal {
        url: format!(
            "{base}/{}",
            opened["terminal_id"].as_str().expect("terminal id")
        ),
        client: client.clone(),
        seen: String::new(),
        next: 0,
    };

    // The folder's name is not typed; the shell prints it.
    let name = folder
        .path()
        .file_name()
        .expect("folder name")
        .to_string_lossy()
        .into_owned();
    terminal
        .type_text("\"at \" + (Split-Path -Leaf (Get-Location))\r")
        .await;
    terminal.read_until(&format!("at {name}")).await;

    terminal.type_text("Start-Sleep -Seconds 120\r").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    terminal.type_text("\u{3}").await;
    terminal.type_text("\"back-\" + (6 * 7)\r").await;
    terminal.read_until("back-42").await;

    terminal
        .type_text(
            "$p = Start-Process ping -ArgumentList '-n','300','127.0.0.1' -WindowStyle Hidden \
             -PassThru; \"child=$($p.Id);\"\r",
        )
        .await;
    let child: u32 = loop {
        terminal.read_until("child=").await;
        let after = terminal.seen.rsplit("child=").next().unwrap_or_default();
        if let Some((digits, _)) = after.split_once(';') {
            if let Ok(pid) = digits.parse() {
                break pid;
            }
        }
        terminal.seen.clear();
        terminal.read_until(";").await;
    };
    assert!(running(child), "the started program runs");

    let closed = client.delete(&terminal.url).send().await.expect("close");
    assert_eq!(closed.status(), reqwest::StatusCode::NO_CONTENT);
    let start = Instant::now();
    while running(child) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "program {child} stayed behind"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    server.abort();
}
