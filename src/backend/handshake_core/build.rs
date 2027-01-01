fn main() {
    // The embedded Surreal schema and its Rust bootstrap are the only storage build inputs.
    println!("cargo:rerun-if-changed=src");
    check_c_runtime();
}

/// Two C runtimes in one program corrupt its memory, and a shipped program must have the runtime built in.
/// Both are set in .cargo/config.toml of the repository root.
fn check_c_runtime() {
    for name in ["LLAMA_STATIC_CRT", "CMAKE_MSVC_RUNTIME_LIBRARY"] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    if var("CARGO_CFG_TARGET_ENV") != "msvc" {
        return;
    }
    let built_in = var("CARGO_CFG_TARGET_FEATURE")
        .split(',')
        .any(|feature| feature == "crt-static");
    let llama = std::env::var_os("CARGO_FEATURE_LLAMA_CPP_RUNTIME_ENGINE").is_some();
    let llama_built_in =
        var("LLAMA_STATIC_CRT") == "1" && var("CMAKE_MSVC_RUNTIME_LIBRARY") == "MultiThreaded";
    if llama && built_in != llama_built_in {
        panic!(
            "llama.cpp and the Rust code would get different C runtimes. Start cargo inside the repository, without \
             RUSTFLAGS in the environment, so that .cargo/config.toml of the repository root sets both."
        );
    }
    if var("PROFILE") == "release" && !built_in {
        panic!(
            "a release build must have the C runtime built in (crt-static). Start cargo inside the repository, without \
             RUSTFLAGS in the environment, so that .cargo/config.toml of the repository root applies."
        );
    }
}
