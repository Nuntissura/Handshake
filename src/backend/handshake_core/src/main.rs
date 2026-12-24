use handshake_core::backend_runtime::{RuntimeHandle, RuntimeOptions};
use tokio::sync::oneshot;

fn main() {
    // Before the store opens, so that an app that starts meanwhile can see this backend.
    let owner = watch_owner();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(10 * 1024 * 1024)
        .build()
        .expect("Failed building the Runtime")
        .block_on(tokio::task::LocalSet::new().run_until(async move {
            let options = match RuntimeOptions::from_env().await {
                Ok(options) => options,
                Err(error) => {
                    tracing::error!(error = %error, "handshake_core failed to start");
                    std::process::exit(1);
                }
            };
            let mut runtime = RuntimeHandle::start(options, None);
            tokio::select! {
                result = runtime.wait() => {
                    if let Err(error) = result {
                        tracing::error!(error = %error, "handshake_core runtime failed");
                        // After a failure the runtime owner stays pending with its live workers
                        // and never returns. The end of the process ends the workers and
                        // releases the socket.
                        std::process::exit(1);
                    }
                    return;
                }
                _ = shutdown_signal() => runtime.request_shutdown(),
                _ = owner_ended(owner) => {
                    tracing::info!(target: "handshake_core", "the app that started this backend ended; beginning graceful shutdown");
                    runtime.request_shutdown();
                }
            }
            if let Err(error) = runtime.wait().await {
                tracing::error!(error = %error, "handshake_core runtime failed");
                // As above: the end of the process ends the retained owner.
                std::process::exit(1);
            }
        }));
}

/// WP-1 MT-013 (F1 graceful shutdown): resolves on the first OS shutdown signal
/// so `axum::serve(...).with_graceful_shutdown(...)` returns cleanly, letting the
/// ordered teardown (embedded-model STOP emit + ledger drain + lease release +
/// embedded-storage shutdown) run instead of being OS-killed mid-flight. Awaits Ctrl-C on
/// all platforms and SIGTERM additionally on Unix.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(target: "handshake_core", error = %err, "failed to install Ctrl-C handler");
            // If the handler cannot be installed, never resolve on this arm.
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(err) => {
                tracing::error!(target: "handshake_core", error = %err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }

    tracing::info!(target: "handshake_core", "shutdown signal received; beginning graceful shutdown");
}


async fn owner_ended(owner: Option<oneshot::Receiver<()>>) {
    match owner {
        Some(ended) => {
            let _ = ended.await;
        }
        None => std::future::pending().await,
    }
}

/// The app starts its backend with `--stop-with-process <app pid>` (MT-227): when that process ends, this one
/// shuts down the same way as on Ctrl-C. Without the argument nothing changes.
#[cfg(windows)]
fn watch_owner() -> Option<oneshot::Receiver<()>> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::{
        CreateMutexW, OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE,
    };
    let mut arguments = std::env::args().skip(1);
    arguments.find(|argument| argument == "--stop-with-process")?;
    let owner: u32 = arguments.next()?.parse().ok()?;
    // The app waits on this name before it starts a new backend (handshake_native/src/own_backend.rs). The
    // name lasts as long as this process.
    let address = std::env::var("HANDSHAKE_BACKEND_LISTEN_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:37501".to_owned());
    let name: Vec<u16> = format!("Local\\HandshakeOwnedBackend-{address}\0")
        .encode_utf16()
        .collect();
    unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, owner) } as usize;
    let (ended, wait) = oneshot::channel();
    // A thread of its own: the runtime must not wait for it when it ends for another reason.
    std::thread::spawn(move || {
        // No handle: the owner is already gone.
        if process != 0 {
            unsafe { WaitForSingleObject(process as HANDLE, INFINITE) };
        }
        let _ = ended.send(());
    });
    Some(wait)
}

#[cfg(not(windows))]
fn watch_owner() -> Option<oneshot::Receiver<()>> {
    None
}
