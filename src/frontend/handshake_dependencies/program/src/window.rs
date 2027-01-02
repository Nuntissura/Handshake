//! What a person sees after the installation of Handshake, in the dialogs of Windows: the list with the sizes, the progress
//! and the result. Nothing is fetched before they said yes.

mod dialog;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

use handshake_dependencies::{choose_own, install_all, item, on_this_computer, to_do, Item, Order, Places};
use tokio::sync::Notify;

use dialog::{Answer, Dialog, Handle};

const LATER: &str = "You can fetch them at any time in Handshake, under Settings > Notes > Dependencies.";

/// Whether everything is here at the end.
pub fn show(folder: &Path, places: &Places) -> bool {
    loop {
        let missing = to_do(folder);
        if missing.is_empty() {
            return true;
        }
        let Some(wanted) = ask(&missing, folder, places) else { return false };
        let result = fetch(wanted, folder);
        let failed = match result {
            Some(failed) if failed.is_empty() => {
                Dialog { title: "Everything that Handshake uses is here", yes: None, no: "Close", ..Dialog::default() }.show();
                return to_do(folder).is_empty();
            }
            Some(failed) => failed,
            None => return false,
        };
        let text = format!("{}\n\nHandshake works without them, with less. What came so far is kept. {LATER}", failed.join("\n"));
        let again = Dialog { title: "Not everything could be fetched", text, yes: Some("Try again"), no: "Close", ..Dialog::default() };
        if again.show() == Answer::No {
            return false;
        }
    }
}

/// Shows what would be fetched. `None`: not now.
fn ask(missing: &[Order], folder: &Path, places: &Places) -> Option<Vec<Order>> {
    let own: Vec<_> = missing.iter().filter_map(|order| Some((order.item(), on_this_computer(&order.item().id, places)?))).collect();
    let is_own = |item: &Item| own.iter().any(|(own, _)| own.id == item.id);
    let text = |use_own: bool| {
        let fetched = || missing.iter().map(Order::item).filter(|item| !(use_own && is_own(item)));
        let bytes = fetched().map(Item::bytes).sum();
        format!(
            "{} programs, {} in total. They come from their makers, are checked against a fixed checksum, and go into a \
             folder of Handshake for you alone. Nothing else on this computer changes.\n\nHandshake works without them, \
             with less. {LATER}\n\n<a>What each one is for, its source, licence and checksum</a>",
            fetched().count(),
            size(bytes)
        )
    };
    let list = missing.iter().map(Order::item).map(|item| format!("{} {}, {}", item.name, item.version, size(item.bytes())));
    let names: Vec<&str> = own.iter().map(|(item, _)| item.name.as_str()).collect();
    let tick = format!("Use what is already on this computer: {}", names.join(", "));
    let dialog = Dialog {
        title: "Fetch the programs that Handshake uses?",
        text: text(false),
        details: list.collect::<Vec<_>>().join("\n"),
        tick: (!own.is_empty()).then(|| (tick, text(true))),
        link: std::env::current_exe().ok().map(|program| program.with_file_name("dependencies.txt")),
        yes: Some("Fetch"),
        no: "Later",
        ..Dialog::default()
    };
    let Answer::Yes { ticked } = dialog.show() else { return None };
    if ticked {
        for (item, file) in &own {
            // One that cannot be used stays in the list and is fetched.
            let _ = choose_own(&item.id, file, folder);
        }
    }
    Some(to_do(folder))
}

#[derive(Default)]
struct Shared {
    /// What is being fetched now.
    name: String,
    /// What came of each item. One that failed counts only for what came of it.
    bytes: BTreeMap<String, u64>,
    /// What failed and why, once all is done.
    done: Option<Vec<String>>,
}

/// Fetches with a bar. The result is what failed; `None`: the person stopped it.
fn fetch(orders: Vec<Order>, folder: &Path) -> Option<Vec<String>> {
    let all: u64 = orders.iter().map(|order| order.item().bytes()).sum();
    let shared = Arc::new(Mutex::new(Shared::default()));
    let stop = Arc::new(Notify::new());
    let worker = {
        let (shared, stop, folder) = (shared.clone(), stop.clone(), folder.to_owned());
        thread::spawn(move || {
            let failed = work(&orders, &folder, &shared, &stop);
            lock(&shared).done = failed;
        })
    };
    let seen = shared.clone();
    let tick = move |window: Handle| {
        let shared = lock(&seen);
        if shared.done.is_some() {
            return window.close();
        }
        let bytes = shared.bytes.values().sum();
        window.progress(bytes, all);
        window.text(&format!("{}\n{} of {}", shared.name, size(bytes), size(all)));
    };
    Dialog { title: "Fetching the programs", text: "\n".to_owned(), no: "Stop", every_moment: Some(Box::new(tick)), ..Dialog::default() }.show();
    stop.notify_one();
    // Unpacking ends properly before this program does.
    let worked = worker.join();
    let done = lock(&shared).done.take();
    if worked.is_err() { Some(vec!["the program for fetching stopped".to_owned()]) } else { done }
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `None` when it was stopped.
fn work(orders: &[Order], folder: &Path, shared: &Mutex<Shared>, stop: &Notify) -> Option<Vec<String>> {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => return Some(vec![error.to_string()]),
    };
    let progress = |progress: handshake_dependencies::Progress| {
        let mut shared = lock(shared);
        shared.bytes.insert(progress.id.to_owned(), progress.bytes);
        shared.name = item(progress.id).map(|item| item.name.clone()).unwrap_or_default();
    };
    let results = runtime.block_on(async {
        tokio::select! {
            results = install_all(orders, folder, progress) => Some(results),
            () = stop.notified() => None,
        }
    })?;
    let mut failed: Vec<(String, Vec<&str>)> = Vec::new();
    for (order, (_, result)) in orders.iter().zip(&results) {
        let Err(error) = result else { continue };
        let why = error.to_string();
        match failed.iter_mut().find(|(other, _)| *other == why) {
            Some((_, names)) => names.push(&order.item().name),
            None => failed.push((why, vec![&order.item().name])),
        }
    }
    Some(failed.into_iter().map(|(why, names)| format!("{}: {why}.", names.join(", "))).collect())
}

fn size(bytes: u64) -> String {
    match bytes {
        1_000_000_000.. => format!("{:.2} GB", bytes as f64 / 1e9),
        1_000_000.. => format!("{} MB", bytes / 1_000_000),
        _ => format!("{} kB", bytes.div_ceil(1000)),
    }
}
