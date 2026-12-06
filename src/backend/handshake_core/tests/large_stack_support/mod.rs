//! Runs a heavy async integration test on a thread and tokio runtime with an explicit large stack.
//!
//! Debug-build async state machines on the authority-wrapper paths
//! (`with_owned_authority_mutation`, `with_*_capability_registry`, `with_record_user_scope`)
//! reserve multi-MiB frames per poll; one poll chain needs about 35-60 MiB, above the 32 MiB
//! RUST_MIN_STACK profile (MT-172 r07 diag-stack-01). The body future is boxed so it lives on the heap.
use std::future::Future;

pub const LARGE_TEST_STACK_BYTES: usize = 256 * 1024 * 1024;

pub enum Flavor {
    CurrentThread,
    MultiThread { worker_threads: usize },
}

fn stack_bytes() -> usize {
    std::env::var("RUST_MIN_STACK")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map_or(LARGE_TEST_STACK_BYTES, |requested| requested.max(LARGE_TEST_STACK_BYTES))
}

pub fn run_on_large_stack<F, Fut>(name: &str, flavor: Flavor, body: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let stack = stack_bytes();
    let thread = std::thread::Builder::new()
        .name(name.to_owned())
        .stack_size(stack)
        .spawn(move || {
            let mut builder = match flavor {
                Flavor::CurrentThread => tokio::runtime::Builder::new_current_thread(),
                Flavor::MultiThread { worker_threads } => {
                    let mut builder = tokio::runtime::Builder::new_multi_thread();
                    builder.worker_threads(worker_threads);
                    builder
                }
            };
            let runtime = builder
                .enable_all()
                .thread_stack_size(stack)
                .build()
                .expect("build large-stack test runtime");
            runtime.block_on(Box::pin(body()));
        })
        .expect("spawn large-stack test thread");
    if let Err(panic) = thread.join() {
        std::panic::resume_unwind(panic);
    }
}
