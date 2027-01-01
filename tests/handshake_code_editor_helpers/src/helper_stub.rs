//! A helper program for the checks. Its first argument says how it behaves.
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

fn main() {
    match std::env::args().nth(1).as_deref() {
        // Answers every line.
        Some("echo") => {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                println!("{line}");
            }
        }
        // Starts a child, says its process number and waits without reading.
        Some("parent") => {
            let child = Command::new(std::env::current_exe().unwrap())
                .arg("sleep")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            println!("{}", child.id());
            sleep();
        }
        Some("sleep") => sleep(),
        Some("crash") => {
            eprintln!("broken on purpose");
            std::process::exit(7);
        }
        // Writes half of what it promises to stdout and stays.
        Some("half") => {
            print!("Content-Length: 10\r\n\r\nhalf");
            std::io::stdout().flush().unwrap();
        }
        Some("--version") => println!("1.0"),
        other => panic!("unknown behaviour {other:?}"),
    }
}

fn sleep() {
    std::thread::sleep(Duration::from_secs(120));
}
