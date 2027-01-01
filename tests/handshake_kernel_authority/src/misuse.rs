//! Misuses of the issuer. This program must not compile: each marked line is refused with the error it names, and
//! no other line is (tests/issuer/misuse.rs).

use handshake_kernel_authority::{ProcessRoot, ShellAuthority};

fn clone(authority: &ShellAuthority) -> ShellAuthority {
    ShellAuthority::clone(authority) // refused: E0277
}

fn clone_root(root: &ProcessRoot) -> ProcessRoot {
    ProcessRoot::clone(root) // refused: E0277
}

fn copy(authority: ShellAuthority) -> (ShellAuthority, ShellAuthority) {
    (authority, authority) // refused: E0382
}

fn default() -> ShellAuthority {
    ShellAuthority::default() // refused: E0599
}

fn serialize(authority: &ShellAuthority) -> String {
    serde_json::to_string(authority).unwrap() // refused: E0277
}

fn deserialize(text: &str) -> ShellAuthority {
    serde_json::from_str::<ShellAuthority>(text).unwrap() // refused: E0277
}

fn main() {}
