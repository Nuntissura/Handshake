//! A process that holds graphics memory: `holder <address> <installation>`. It takes what it can of the start allowance,
//! tells the process that has the database its number, start time and how much it took, and stays until it is killed.

use std::io::{Read, Write};
use std::net::TcpStream;

fn main() {
    let arguments: Vec<String> = std::env::args().collect();
    let mut start = handshake_gpu_start_allowance::StartAllowance::of(&arguments[2]);
    let held = start.take(3 * handshake_gpu_start_allowance::PART_BYTES);
    let id = std::process::id();
    let birth = handshake_runtime_instance::process_creation_time_100ns(id).expect("own start time");
    let mut owner = TcpStream::connect(&arguments[1]).expect("the process with the database");
    writeln!(owner, "{id} {birth} {held}").expect("sent");
    // Held until the end: the checks kill this process.
    let _ = owner.read(&mut [0]);
}
