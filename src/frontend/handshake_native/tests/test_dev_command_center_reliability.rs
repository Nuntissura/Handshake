//! MT-209: what the reliability view of the Dev Command Center says and offers, from readings as the backend
//! routes give them. No window and no backend: the routes and the pane have their own proofs.

use handshake_native::dev_command_center::client::{request, Limits, McpStatus};
use handshake_native::dev_command_center::projection::{
    ActionAnswer, Command, Fault, Model, Readings, Row, View,
};
use handshake_native::waiting_items::Job;
use serde_json::{json, Value};

const JOB: &str = "018f0000-0000-7000-8000-000000000001";
const ATTEMPT: &str = "018f0000-0000-7000-8000-0000000000aa";

fn job(state: &str, reason: &str, outputs: Value) -> Job {
    serde_json::from_value(json!({
        "job_id": JOB, "job_kind": "micro_task_execution", "protocol_id": "micro_task_executor_v1",
        "state": state, "status_reason": reason, "error_message": null, "job_inputs": null,
        "job_outputs": outputs, "created_at": "2026-12-23T14:02:11Z", "updated_at": "2026-12-23T14:03:11Z",
    }))
    .expect("a job")
}

fn readings(jobs: Result<Vec<Job>, Fault>, followed: Vec<Job>) -> Readings {
    let tools: McpStatus = serde_json::from_value(json!({
        "configuration_problem": null,
        "servers": [{
            "server_id": "files", "configured": true, "network": "none", "tools": ["read"],
            "process": { "state": "running", "pid": 41, "starts": 1, "problem": null },
            "connection": "ready", "health": null,
        }],
        "requests": [],
    }))
    .expect("tool servers");
    let limits: Limits = serde_json::from_value(json!({
        "budget": { "max_concurrent": 2, "max_total_tokens": null },
        "remaining": { "concurrency_permits_available": 1, "tokens_remaining": null },
        "live_sessions": 1,
    }))
    .expect("limits");
    Readings { jobs, followed, tools: Ok(tools), limits: Ok(limits) }
}

fn read(model: &mut Model, jobs: Result<Vec<Job>, Fault>, followed: Vec<Job>) {
    let ticket = model.start_read();
    model.apply(ticket, readings(jobs, followed));
}

fn row(view: &View, id: &str) -> Row {
    view.rows.iter().find(|row| row.id == id).cloned().unwrap_or_else(|| panic!("no row {id}"))
}

fn job_row(model: &Model) -> Row {
    row(&model.view(), &format!("dcc-job-{JOB}"))
}

fn offers(row: &Row) -> Vec<(&str, bool)> {
    row.offers.iter().map(|offer| (offer.label, offer.enabled)).collect()
}

#[test]
fn a_stop_is_requested_until_the_job_reads_stopped_and_is_sent_once() {
    let mut model = Model::default();
    read(&mut model, Ok(vec![job("running", "running", json!(null))]), Vec::new());
    let stop = format!("dcc-job-{JOB}.stop");

    let sending = model.begin(&stop).expect("offered");
    assert_eq!(sending.command, Command::StopJob { job_id: JOB.to_owned() });
    assert!(request("http://host", &sending.command).url.ends_with(&format!("/jobs/{JOB}/cancel")));
    assert!(model.begin(&stop).is_none(), "a second click sends nothing");
    model.answered(&sending, ActionAnswer::Accepted);

    read(&mut model, Ok(vec![job("running", "running", json!(null))]), Vec::new());
    assert_eq!(job_row(&model).state, "Stop requested");
    assert_eq!(offers(&job_row(&model)), [("Stop", false)]);

    let ticket = model.start_read();
    assert_eq!(ticket.followed, [JOB.to_owned()], "the job is read by its id after it left the lists");
    model.apply(ticket, readings(Ok(Vec::new()), vec![job("cancelled", "stopped_by_user", json!(null))]));
    assert_eq!(job_row(&model).state, "Stopped");
    assert!(job_row(&model).offers.is_empty());
}

#[test]
fn the_question_before_a_repeat_tells_whether_the_model_is_asked_again() {
    for (recorded, label, words) in [
        (false, "Repeat the step", "may have been paid already"),
        (true, "Run the checks", "The model is not asked again."),
    ] {
        let mut model = Model::default();
        let outputs = json!({ "recovery": {
            "attempt_id": ATTEMPT, "provider_result_recorded": recorded,
            "allowed_actions": ["retry_unconfirmed_attempt"],
        }});
        read(&mut model, Ok(vec![job("awaiting_user", "unconfirmed_side_effect", outputs)]), Vec::new());
        let offer = job_row(&model).offers[0].clone();
        assert_eq!(offer.label, label);
        assert!(offer.question.contains(words), "{}", offer.question);
        let sent = request("http://host", &offer.command);
        assert!(sent.url.ends_with(&format!("/jobs/{JOB}/resume")));
        assert_eq!(sent.body, Some(json!({ "retry_unconfirmed_attempt": ATTEMPT })));
    }
}

#[test]
fn an_unreachable_backend_keeps_the_rows_and_offers_nothing_and_another_sign_in_takes_nothing_over() {
    let mut model = Model::default();
    read(&mut model, Ok(vec![job("running", "running", json!(null))]), Vec::new());
    let limit = row(&model.view(), "dcc-limit-sessions-at-once");
    assert_eq!((limit.state, limit.lines), ("Limited", vec!["Limit 2".to_owned(), "Left 1".to_owned()]));
    assert_eq!(row(&model.view(), "dcc-limit-tokens").state, "No limit");
    assert_eq!(row(&model.view(), "dcc-mcp-server-files").state, "Running");

    read(&mut model, Err(Fault::Unreachable), Vec::new());
    assert!(job_row(&model).stale);
    assert_eq!(offers(&job_row(&model)), [("Stop", false)]);
    assert!(model.begin(&format!("dcc-job-{JOB}.stop")).is_none());
    assert!(model.view().notes.iter().any(|note| note.contains("the backend did not answer")));

    read(&mut model, Ok(vec![job("running", "running", json!(null))]), Vec::new());
    let sending = model.begin(&format!("dcc-job-{JOB}.stop")).expect("offered again");
    let ticket = model.start_read();
    model.reset();
    model.apply(ticket, readings(Ok(vec![job("running", "running", json!(null))]), Vec::new()));
    model.answered(&sending, ActionAnswer::Accepted);
    assert!(model.view().rows.is_empty(), "a reading of the old sign-in is dropped");
}
