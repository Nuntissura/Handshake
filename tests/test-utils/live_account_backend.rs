//! An owned product backend with a real Owner login and a private native channel.

use std::fs;
use std::net::SocketAddr;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_account_activation::{parse_workspace_activation_ack, WorkspaceActivationExpected};
use handshake_app_state_session::{Action, AuthenticatedContext, SignIn};
use handshake_backend_connection::Authorize;
use mcp_wire::binding::{write_binding_at, McpBinding};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::runtime::Runtime;
use uuid::Uuid;

const RECIPIENT_LANE: &str = "server/member-enrollment-recipient/admission-v1";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct LiveBackend {
    pub base: String,
    client: reqwest::Client,
    account: Arc<AuthenticatedContext>,
    process: OwnedProcess,
}

impl LiveBackend {
    pub fn start(runtime: &Runtime) -> Self {
        let artifacts = canonical_env_path("HANDSHAKE_ARTIFACTS_ROOT");
        let owner = canonical_env_path("HANDSHAKE_TEST_STAGE_BINDING_ROOT");
        assert!(owner != artifacts && owner.starts_with(&artifacts));
        let root = tempfile::Builder::new()
            .prefix("live-account-")
            .tempdir_in(owner)
            .expect("create isolated proof runtime");
        let data = root.path().join("store");
        fs::create_dir(&data).expect("create fresh backend data directory");
        let binding = root.path().join("native-channel.json");
        let channel = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let native_session = McpBinding::for_current_process(String::new(), None, channel.clone())
            .expect("identify the proof's native channel owner");
        write_binding_at(&binding, &native_session).expect("publish proof-owned native channel");
        let report = root.path().join("listen.json");
        let executable = canonical_env_path("HSK_TEST_BACKEND_BIN");
        assert!(executable.is_file(), "candidate backend must be a file");
        let installation = installation_hash(&data);
        let key = keyring::Entry::new(
            &format!("handshake-member-enrollment-recipient-{installation}"),
            RECIPIENT_LANE,
        )
        .expect("derive exact proof-store credential name");
        assert!(
            matches!(key.get_attributes(), Err(keyring::Error::NoEntry)),
            "proof store must start with an unused credential identity"
        );
        let stdout =
            fs::File::create(root.path().join("backend.stdout.log")).expect("backend stdout");
        let stderr =
            fs::File::create(root.path().join("backend.stderr.log")).expect("backend stderr");
        let keeper = start_lifetime_process(root.path());
        let owner_pid = keeper.id();
        let mut process = OwnedProcess {
            child: None,
            keeper: Some(keeper),
            key,
            key_lock: data.join(format!("member-enrollment-recipient-{installation}.lock")),
            binding: binding.clone(),
            root: Some(root),
        };
        let runtime_dir = process.root.as_ref().expect("owned runtime").path();
        let child = Command::new(executable)
            .arg("--stop-with-process")
            .arg(owner_pid.to_string())
            .current_dir(runtime_dir)
            .env("HANDSHAKE_STORAGE_MODE", "surreal_embedded")
            .env("HANDSHAKE_DATA_DIR", &data)
            .env("HANDSHAKE_STAGE_BINDING_FILE", &binding)
            .env("HANDSHAKE_BACKEND_LISTEN_ADDR", "127.0.0.1:0")
            .env("HANDSHAKE_BACKEND_LISTEN_REPORT_FILE", &report)
            .env(
                "HANDSHAKE_HOST_SCOPE_ID",
                format!("proof-{}", Uuid::new_v4()),
            )
            .env("TMP", runtime_dir)
            .env("TEMP", runtime_dir)
            .env("LOCALAPPDATA", runtime_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("start the assigned product backend");
        process.child = Some(child);
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .expect("bounded proof client");
        let base = process.wait_for_health(runtime, &client, &report);
        assert!(
            process.has_recipient_lock() && process.key.get_attributes().is_ok(),
            "healthy backend must own the exact proof-store credential"
        );
        let mut sign_in = SignIn::default();
        sign_in.account_name = "proof-owner".to_owned();
        let password = format!("{}{}", Uuid::new_v4(), Uuid::new_v4());
        for action in [Action::CreateFirstAccount, Action::LogIn] {
            sign_in.password.clone_from(&password);
            let job = sign_in
                .begin(action, &base, channel.clone())
                .expect("start Owner operation");
            runtime.block_on(handshake_backend_account::run(job));
            sign_in.update(true);
            assert!(
                sign_in.error().is_none(),
                "Owner operation failed: {:?}",
                sign_in.error()
            );
        }
        let account = sign_in
            .context()
            .expect("issued real Owner session")
            .clone();
        Self {
            base,
            client,
            account,
            process,
        }
    }

    pub fn authenticated(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        self.account
            .authorize_builder(request)
            .expect("authorize the request for the issuing backend")
    }

    pub fn account(&self) -> Arc<AuthenticatedContext> {
        self.account.clone()
    }

    pub fn create_workspace(&self, runtime: &Runtime, name: &str) -> Value {
        runtime.block_on(async {
            let response = self
                .authenticated(self.client.post(format!("{}/api/workspaces", self.base)))
                .json(&json!({"name": name}))
                .send()
                .await
                .expect("create real workspace");
            let workspace: Value = response
                .error_for_status()
                .expect("workspace creation succeeded")
                .json()
                .await
                .expect("workspace creation response");
            let id = workspace
                .get("id")
                .or_else(|| workspace.pointer("/workspace/id"))
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .expect("workspace has an id");
            let operation = Uuid::new_v4();
            let request = self
                .client
                .post(format!("{}/api/authority/session", self.base))
                .timeout(Duration::from_secs(120))
                .json(&json!({"operation_id": operation, "workspace_id": id}));
            let response = self
                .client
                .execute(
                    self.account
                        .authorize(request)
                        .expect("authorize workspace activation"),
                )
                .await
                .expect("activate real workspace")
                .error_for_status()
                .expect("activation succeeded");
            parse_workspace_activation_ack(
                response.json().await.expect("activation response"),
                &WorkspaceActivationExpected {
                    operation_id: operation,
                    owner_account_id: &self.account.account_id,
                    actor_principal_id: &self.account.principal_id,
                    authenticated_session_id: &self.account.session_id,
                    access_space_id: &self.account.access_space_id,
                    workspace_id: id,
                },
            )
            .expect("typed acknowledgement matches exact workspace and session");
            workspace
        })
    }

    pub fn hold_binding(&self) -> HeldBinding {
        let path = self.process.binding.clone();
        let held = path.with_extension("held");
        fs::rename(&path, &held).expect("hold fixture-owned binding");
        HeldBinding { path, held }
    }

    pub fn delete_workspace(&self, runtime: &Runtime, workspace: &str) -> u16 {
        runtime.block_on(async {
            self.authenticated(
                self.client
                    .delete(format!("{}/api/workspaces/{workspace}", self.base)),
            )
            .send()
            .await
            .expect("delete proof-owned workspace")
            .status()
            .as_u16()
        })
    }

    pub fn assert_cleanup(&mut self) {
        self.process
            .finish(false)
            .expect("reap backend and clean its exact owned resources");
    }
}

pub struct HeldBinding {
    path: PathBuf,
    held: PathBuf,
}

impl HeldBinding {
    pub fn restore(self) {
        fs::rename(&self.held, &self.path).expect("restore fixture-owned binding");
    }
}

impl Drop for HeldBinding {
    fn drop(&mut self) {
        if self.held.exists() {
            if let Err(error) = fs::rename(&self.held, &self.path) {
                eprintln!("Could not restore proof-owned binding: {error}");
            }
        }
    }
}

struct OwnedProcess {
    child: Option<Child>,
    keeper: Option<Child>,
    key: keyring::Entry,
    key_lock: PathBuf,
    binding: PathBuf,
    root: Option<tempfile::TempDir>,
}

impl OwnedProcess {
    fn has_recipient_lock(&self) -> bool {
        fs::symlink_metadata(&self.key_lock).is_ok_and(|metadata| metadata.is_file())
    }

    fn wait_for_health(
        &mut self,
        runtime: &Runtime,
        client: &reqwest::Client,
        report: &Path,
    ) -> String {
        let child = self.child.as_mut().expect("owned child");
        let keeper = self.keeper.as_mut().expect("owned lifetime process");
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            assert!(
                keeper.try_wait().expect("poll proof owner").is_none(),
                "backend's proof owner exited during startup"
            );
            assert!(
                child
                    .try_wait()
                    .expect("read backend process status")
                    .is_none(),
                "backend exited during startup"
            );
            if let Some(report) = fs::read(report)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            {
                assert_eq!(report["schema_id"], "handshake.backend-listen-report.v1");
                assert_eq!(report["pid"].as_u64(), Some(u64::from(child.id())));
                let address: SocketAddr = report["listen_addr"]
                    .as_str()
                    .expect("listen address")
                    .parse()
                    .expect("valid listen address");
                assert!(address.ip().is_loopback() && address.port() != 0);
                let base = format!("http://{address}");
                let healthy = runtime.block_on(async {
                    let response = client
                        .get(format!("{base}/health"))
                        .timeout(Duration::from_secs(2))
                        .send()
                        .await
                        .ok()?;
                    response.error_for_status().ok()?.json::<Value>().await.ok()
                });
                if healthy.is_some_and(|body| body["db_status"] == "ok") {
                    return base;
                }
            }
            assert!(
                Instant::now() < deadline,
                "owned backend did not become healthy"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn retire(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(120);
        let owner_status = if let Some(keeper) = self.keeper.as_mut() {
            drop(keeper.stdin.take());
            let status = wait_for_exit(keeper, deadline)?;
            self.keeper = None;
            Some(status)
        } else {
            None
        };
        let backend_status = if let Some(child) = self.child.as_mut() {
            let status = wait_for_exit(child, deadline)?;
            self.child = None;
            Some(status)
        } else {
            None
        };
        match self.key.get_attributes() {
            Err(keyring::Error::NoEntry) => {}
            Ok(_) if self.has_recipient_lock() => {
                self.key
                    .delete_credential()
                    .map_err(|error| error.to_string())?;
                if !matches!(self.key.get_attributes(), Err(keyring::Error::NoEntry)) {
                    return Err("proof credential still exists after cleanup".into());
                }
            }
            Ok(_) => {
                return Err(
                    "proof credential cleanup lacks the product's exact lock witness".into(),
                )
            }
            Err(error) => return Err(error.to_string()),
        }
        if let Some(status) = owner_status.filter(|status| !status.success()) {
            return Err(format!("proof owner exited with {status}"));
        }
        if let Some(status) = backend_status.filter(|status| !status.success()) {
            return Err(format!("owned backend exited with {status}"));
        }
        Ok(())
    }

    fn finish(&mut self, retain_runtime: bool) -> Result<(), String> {
        let result = self.retire();
        if let Some(root) = self.root.take() {
            if retain_runtime || result.is_err() {
                eprintln!("Retained proof runtime {}", root.keep().display());
            } else {
                root.close().map_err(|error| error.to_string())?;
            }
        }
        result
    }
}

impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if self.root.is_some() {
            if let Err(error) = self.finish(std::thread::panicking()) {
                eprintln!("Proof-owned resources did not settle: {error}");
            }
        }
    }
}

fn start_lifetime_process(directory: &Path) -> Child {
    let system = PathBuf::from(std::env::var_os("SystemRoot").expect("Windows system directory"));
    assert!(
        system.is_absolute(),
        "Windows system directory must be absolute"
    );
    let shell = system.join("System32/WindowsPowerShell/v1.0/powershell.exe");
    Command::new(shell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[void][Console]::In.ReadLine()",
        ])
        .current_dir(directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .expect("start the proof's private backend lifetime process")
}

fn wait_for_exit(child: &mut Child, deadline: Instant) -> Result<ExitStatus, String> {
    loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "process {} still retiring after the proof deadline",
                child.id()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn canonical_env_path(name: &str) -> PathBuf {
    let path = PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("missing {name}")));
    assert!(path.is_absolute(), "{name} must be absolute");
    ordinary_path(&path)
}

fn ordinary_path(path: &Path) -> PathBuf {
    let canonical = fs::canonicalize(path).expect("resolve owned proof path");
    let spelling = canonical.to_str().expect("UTF-8 proof path");
    PathBuf::from(spelling.strip_prefix(r"\\?\").unwrap_or(spelling))
}

fn installation_hash(data: &Path) -> String {
    let store = ordinary_path(data).join("handshake-surreal");
    let identity = serde_json::to_vec(&(store.to_string_lossy(), "handshake", "primary"))
        .expect("serialize proof-store identity");
    format!("{:x}", Sha256::digest(identity))
}
