//! Browser transport conformance only. This example never opens a Desktop database.
use handshake_companion::{pair, Capture, Destination, Operation, Receiver, Refusal};
use serde_json::{json, Value};
use std::io::BufRead;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Observer(Arc<Mutex<Option<Value>>>);
impl Receiver for Observer {
    async fn destination(&self) -> Result<Destination, Refusal> {
        Ok(Destination {
            account: "Fixture account".into(),
            persona: "Review".into(),
            instance: "fixture-desktop-019".into(),
            project: "design-019".into(),
            name: "Design".into(),
        })
    }
    async fn lookup(&self, c: &Operation) -> Result<Option<String>, Refusal> {
        match &*self.0.lock().unwrap() {
            None => Ok(None),
            Some(v) if v["capture"] == c.id && v["sha256"] == c.digest => {
                Ok(Some(v["receipt"].as_str().unwrap().to_string()))
            }
            _ => Err(Refusal::Used),
        }
    }
    async fn save(&self, c: &Capture, _: &std::sync::atomic::AtomicBool) -> Result<(), Refusal> {
        let mut slot = self.0.lock().unwrap();
        if slot.is_some() {
            return Err(Refusal::Used);
        }
        *slot = Some(
            json!({"receipt":format!("transport-{}",c.id),"sha256":c.digest,"capture":c.id,"project":"design-019","count":1}),
        );
        Ok(())
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() {
    let observer = Observer::default();
    let code = pair(observer.clone()).await.expect("loopback pairing");
    println!(
        "{}",
        json!({"code":code,"destination":observer.destination().await.unwrap()})
    );
    for cmd in std::io::stdin().lock().lines().map_while(Result::ok) {
        if cmd == "inspect" {
            println!(
                "{}",
                observer
                    .0
                    .lock()
                    .unwrap()
                    .as_ref()
                    .cloned()
                    .unwrap_or(json!({"count":0}))
            );
        }
    }
}
