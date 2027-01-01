//! Starts a child, writes both process numbers to the file `started` in its folder, and stays.
use std::process::{Command, Stdio};
use std::time::Duration;

fn main() {
    if std::env::args().nth(1).as_deref() != Some("child") {
        let child = Command::new(std::env::current_exe().unwrap())
            .arg("child")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::fs::write("writing", format!("{} {}", std::process::id(), child.id())).unwrap();
        std::fs::rename("writing", "started").unwrap();
    }
    std::thread::sleep(Duration::from_secs(120));
}
