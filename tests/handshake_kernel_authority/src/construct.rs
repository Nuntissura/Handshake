//! As misuse.rs, for building the types from their parts. Its own program, because the compiler looks at private
//! fields only when everything else is right.

use handshake_kernel_authority::{Attribution, ProcessRoot, ShellAuthority, ShellGeneration};

fn construct(generation: ShellGeneration) -> ShellAuthority {
    ShellAuthority { generation } // refused: E0451
}

fn construct_generation(attribution: Attribution) -> ShellGeneration {
    ShellGeneration { attribution, ..todo!() } // refused: E0451
}

fn construct_root() -> ProcessRoot {
    ProcessRoot { process_id: 1, ..todo!() } // refused: E0451
}

fn main() {}
