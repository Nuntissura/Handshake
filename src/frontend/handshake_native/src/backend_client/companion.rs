//! Human-initiated browser imports. Pairing keys never enter rendered or diagnostic text.
use super::{
    authenticated_expect_success, get_json, post_json_expect_value_authenticated,
    AccountContext,
};
use handshake_app_state_workspace::ProjectItem;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

#[derive(Clone)]
struct Scope {
    base: String,
    account: AccountContext,
    project: String,
    pairing: uuid::Uuid,
}
impl Scope {
    fn body(&self) -> Value {
        json!({"workspace_id":self.project,"approve_external_import":true,"pairing":self.pairing})
    }
    async fn pair(&self) -> Result<Delivery, &'static str> {
        let issued = Instant::now();
        let value = post_json_expect_value_authenticated(
            &handshake_backend_connection::shared_client(),
            self.account.clone(),
            &format!("{}/companion/pair", self.base),
            &self.body(),
            Duration::from_secs(30),
        )
        .await
        .map_err(|err| {
            if err.to_string().contains("403") {
                "Access denied. Sign in again or check the project's import permissions."
            } else {
                "Desktop is offline or did not respond. Retry when connected."
            }
        })?;
        if value["destination"]["project"] != self.project
            || self
                .account
                .as_ref()
                .is_none_or(|a| value["destination"]["account"] != a.account_id)
        {
            return Err("The account or project changed.");
        }
        let root = value["root_id"]
            .as_str()
            .ok_or("Missing source root.")?
            .to_owned();
        let code = value["code"]
            .as_str()
            .ok_or("Missing pairing code.")?
            .to_owned();
        let profile = value["destination"]["persona"]
            .as_str()
            .ok_or("Missing profile.")?
            .to_owned();
        Ok(Delivery::Paired {
            root,
            code,
            issued,
            profile,
        })
    }
    async fn revoke(&self) -> Result<Delivery, &'static str> {
        let client = handshake_backend_connection::shared_client();
        let request = client
            .post(format!("{}/companion/revoke", self.base))
            .json(&json!({"workspace_id":self.project,"approve_external_import":false,"pairing":self.pairing}))
            .timeout(Duration::from_secs(10));
        authenticated_expect_success(&client, self.account.clone(), "POST", request)
            .await
            .map_err(|_| "Revocation unconfirmed. Keep the code private until it expires.")?;
        Ok(Delivery::Revoked)
    }
    async fn check(&self, root: Option<&str>) -> Result<Delivery, &'static str> {
        let exact = root.is_some();
        let query = [("workspace_id".to_owned(), self.project.clone())];
        let client = handshake_backend_connection::shared_client();
        let verified = if exact {
            let result = post_json_expect_value_authenticated(
                &client,
                self.account.clone(),
                &format!("{}/companion/operation", self.base),
                &json!({"workspace_id":self.project,
                    "approve_external_import":false,"pairing":self.pairing}),
                Duration::from_secs(10),
            )
            .await
            .map_err(|_| {
                "Could not verify this pairing. Check your session and project permissions."
            })?;
            result["receipt"].as_str().map(str::to_owned)
        } else {
            None
        };
        let roots;
        let root = match root {
            Some(id) => id,
            None => {
                roots = get_json(
                    &client,
                    self.account.clone(),
                    &format!("{}/knowledge/ingestion/roots", self.base),
                    &query,
                )
                .await
                .map_err(|_| "Could not check the project. Retry when connected.")?;
                let account = self.account.as_ref().ok_or("Sign in again.")?;
                let key = serde_json::to_vec(&(&account.account_id, &account.access_space_id))
                    .map_err(|_| "Account unavailable.")?;
                let path = format!(
                    "imports/browser-companion/{}",
                    hex::encode(Sha256::digest(key))
                );
                roots["roots"]
                    .as_array()
                    .and_then(|list| {
                        list.iter().find(|r| {
                            r["workspace_id"] == self.project
                                && r["repo_relative_path"] == path
                                && r["root_kind"] == "external_import"
                        })
                    })
                    .and_then(|r| r["root_id"].as_str())
                    .ok_or("No browser selections in this project yet.")?
            }
        };
        let rows = get_json(
            &client,
            self.account.clone(),
            &format!("{}/knowledge/ingestion/roots/{root}/sources", self.base),
            &query,
        )
        .await
        .map_err(|_| "Could not check the project. Retry when connected.")?;
        let source = rows["sources"]
            .as_array()
            .ok_or("Missing source list.")?
            .iter()
            .filter(|s| {
                (!exact
                    || verified
                        .as_deref()
                        .is_some_and(|id| s["provenance"]["receipt"] == id)
                    || (verified.is_none()
                        && s["provenance"]["pairing"] == self.pairing.to_string()))
                    && s["root_id"] == root
                    && s["workspace_id"] == self.project
                    && s["provenance"]["source_kind"] == "external_import"
            })
            .max_by_key(|s| s["created_at"].as_str())
            .ok_or(if exact {
                "No receipt for this pairing yet. Check Chrome before retrying."
            } else {
                "No browser selections in this project yet."
            })?;
        let id = source["source_id"].as_str().ok_or("Missing source ID.")?;
        let receipts = get_json(
            &client,
            self.account.clone(),
            &format!("{}/knowledge/ingestion/sources/{id}/receipts", self.base),
            &query,
        )
        .await
        .map_err(|_| "Receipt unavailable. Check again before retrying.")?;
        let accepted = verified_resource(source, &receipts)?;
        Ok(Delivery::Recent(accepted))
    }
}
struct Resource {
    receipt: String,
    origin: String,
    text: String,
    annotation: String,
    captured: String,
}
fn verified_resource(source: &Value, receipts: &Value) -> Result<Resource, &'static str> {
    let failure = "The saved file and receipt do not match.";
    let p = &source["provenance"];
    let receipt = p["receipt"].as_str().ok_or(failure)?;
    let raw = p["raw"].as_str().ok_or(failure)?;
    let digest = hex::encode(Sha256::digest(raw.as_bytes()));
    let doc: Value = serde_json::from_str(raw).map_err(|_| failure)?;
    if source["stale"] != false
        || source["content_hash"] != digest
        || doc["id"] != p["capture"]
        || doc["kind"] != "selection"
        || doc["receiver"] != "desktop"
        || !source["last_index_receipt_event_id"].is_string()
        || !receipts["receipts"]
            .as_array()
            .ok_or(failure)?
            .iter()
            .any(|r| {
                r["receipt_id"] == receipt
                    && r["content_hash"] == digest
                    && r["source_id"] == source["source_id"]
                    && r["receipt_event_id"] == source["last_index_receipt_event_id"]
                    && r["status"] == "success"
            })
    {
        return Err(failure);
    }
    Ok(Resource {
        receipt: receipt.to_owned(),
        origin: format!(
            "{}{}",
            doc["origin"].as_str().ok_or(failure)?,
            doc["path"].as_str().unwrap_or("")
        ),
        text: doc["text"].as_str().ok_or(failure)?.to_owned(),
        annotation: doc["annotation"].as_str().ok_or(failure)?.to_owned(),
        captured: doc["captured_at"].as_str().ok_or(failure)?.to_owned(),
    })
}

enum Delivery {
    Paired {
        root: String,
        code: String,
        issued: Instant,
        profile: String,
    },
    Revoked,
    Recent(Resource),
}

#[derive(Default)]
pub(crate) struct BrowserImport {
    open: bool,
    scope: Option<Scope>,
    pending: Option<oneshot::Receiver<Result<Delivery, &'static str>>>,
    root: Option<String>,
    pairing: Option<(Instant, String)>,
    message: Option<&'static str>,
    resource: Option<Resource>,
    expanded: bool,
    profile: Option<String>,
    checking_pairing: bool,
    closing: bool,
}

fn button(ui: &mut egui::Ui, id: &str, label: &str) -> bool {
    let response = ui
        .push_id(id, |ui| {
            let mut button = egui::Button::new(label);
            if id == "companion.copy" || id == "companion.pair" {
                button = button.fill(ui.visuals().selection.bg_fill);
            }
            ui.add(button)
        })
        .inner;
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_author_id(id.to_owned()));
    response.clicked()
}

impl BrowserImport {
    pub fn trigger(&mut self, ui: &mut egui::Ui, snapshot: bool) {
        if button(ui, "companion.open", "Browser import") && !snapshot {
            self.open = true;
        }
    }
    fn start(
        &mut self,
        rt: &Handle,
        ctx: &egui::Context,
        operation: impl std::future::Future<Output = Result<Delivery, &'static str>> + Send + 'static,
    ) {
        let (tx, rx) = oneshot::channel();
        self.pending = Some(rx);
        self.message = None;
        let ctx = ctx.clone();
        rt.spawn(async move {
            let _ = tx.send(operation.await);
            ctx.request_repaint();
        });
    }
    fn settle(&mut self) {
        let Some(pending) = self.pending.as_mut() else {
            return;
        };
        let result = match pending.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return,
            Err(_) => Err("No response. Check the project before retrying."),
        };
        self.pending = None;
        match result {
            Ok(Delivery::Paired {
                root,
                code,
                issued,
                profile,
            }) => {
                self.profile = Some(profile);
                self.checking_pairing = true;
                self.resource = None;
                self.root = Some(root);
                self.pairing = Some((issued, code));
            }
            Ok(Delivery::Revoked) => {
                if self.closing {
                    *self = Self::default();
                    return;
                }
                self.pairing = None;
                self.message = Some("Pairing revoked.");
            }
            Ok(Delivery::Recent(resource)) => {
                if self.checking_pairing {
                    self.pairing = None;
                    self.checking_pairing = false;
                }
                self.resource = Some(resource);
                self.expanded = false;
            }
            Err(message) => {
                self.closing = false;
                if self.root.is_none() {
                    self.checking_pairing = false;
                }
                self.message = Some(message);
            }
        }
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        runtime: &Handle,
        account: AccountContext,
        base: &str,
        project: Option<&ProjectItem>,
        snapshot: bool,
    ) {
        let active = account.as_ref().filter(|a| a.is_active()).zip(project);
        if self.scope.as_ref().is_some_and(|s| {
            active.is_none_or(|(a, p)| {
                s.base != base
                    || s.project != p.id
                    || s.account.as_ref().is_none_or(|old| {
                        old.session_id != a.session_id
                            || old.account_id != a.account_id
                            || old.access_space_id != a.access_space_id
                            || old.principal_id != a.principal_id
                    })
            })
        }) {
            if snapshot {
                return;
            }
            if let Some(old) = self.scope.take() {
                runtime.spawn(async move {
                    let _ = old.revoke().await;
                });
            }
            *self = Self::default();
        }
        let Some((a, p)) = active else {
            return;
        };
        if !self.open {
            return;
        }
        let scope = self
            .scope
            .get_or_insert_with(|| Scope {
                base: base.to_owned(),
                account: account.clone(),
                project: p.id.clone(),
                pairing: uuid::Uuid::now_v7(),
            })
            .clone();
        if !snapshot {
            self.settle();
            if !self.open {
                return;
            }
        }
        if !snapshot
            && self
                .pairing
                .as_ref()
                .is_some_and(|(issued, _)| issued.elapsed() >= Duration::from_secs(300))
        {
            self.pairing = None;
            self.message = Some("Code expired. Check the last receipt before pairing again.");
        }
        let mut open = true;
        let width = (ctx.content_rect().width() - 40.).clamp(200., 430.);
        crate::app::centred(ctx, egui::Window::new("Browser import")).id(egui::Id::new("companion.window")).open(&mut open)
            .collapsible(false).min_width(180.).default_width(width)
            .default_height((ctx.content_rect().height()-85.).clamp(240.,520.)).vscroll(true).show(ctx,|ui|{
            ui.spacing_mut().interact_size.y = 34.;
            ui.spacing_mut().item_spacing.y = 7.;
            ui.heading(&p.name);
            ui.label(format!("Project  {}",p.id));
            ui.label(format!("Account  {}\nSpace  {}\nPrincipal  {}",a.account_id,a.access_space_id,a.principal_id));
            if let Some(profile)=&self.profile {ui.label(format!("Profile  {}",profile.split(" · ").next().unwrap_or(profile)));}
            ui.separator();
            if self.pending.is_some(){ui.spinner();ui.label(if self.closing {"Revoking code…"} else {"Checking Desktop…"});}
            else if let Some((issued,code))=&self.pairing{
                let remaining=300u64.saturating_sub(issued.elapsed().as_secs());
                ui.label(format!("One selection · code expires in {}:{:02}",remaining/60,remaining%60));
                ui.label("Paste the code in the Chrome companion. Review the project and selection before sending.");
                if button(ui,"companion.copy","Copy pairing code") && !snapshot{
                    ctx.copy_text(code.clone());self.message=Some("Copied. Keep the code private.");
                }
                if button(ui,"companion.revoke","Revoke code") && !snapshot{
                    let task=scope.clone();self.start(runtime,ctx,async move{task.revoke().await});
                }
                ctx.request_repaint_after(Duration::from_secs(1));
            } else {
                ui.label("Allow one reviewed text selection from the Chrome companion. Desktop stores it in Browser selections for this project.");
                if button(ui,"companion.pair","Allow import and pair") && !snapshot{
                    let mut task=scope.clone();task.pairing=uuid::Uuid::now_v7();
                    self.scope=Some(task.clone());self.root=None;self.profile=None;self.resource=None;self.checking_pairing=true;
                    self.start(runtime,ctx,async move{task.pair().await});
                }
            }
            if self.pending.is_none() && button(ui,"companion.check",if self.checking_pairing {"Check this import"} else {"Check latest receipt"}) && !snapshot {
                let root=if self.checking_pairing{self.root.clone()}else{None};
                self.resource=None;
                self.start(runtime,ctx,async move{scope.check(root.as_deref()).await});
            }
            if let Some(message)=self.message{ui.label(message);}
            if let Some(resource)=&self.resource{
                ui.separator();ui.strong("Verified selection");
                if !snapshot {ui.label(&resource.origin);ui.label(&resource.captured);ui.monospace(&resource.receipt);}
                if button(ui,"companion.resource",if self.expanded {"Hide selection"} else {"Open selection"}) && !snapshot {self.expanded=!self.expanded;}
                if self.expanded && !snapshot {
                    ui.strong("Selected text");
                    ui.label(&resource.text);
                    if !resource.annotation.is_empty(){
                        ui.strong("Your note");
                        ui.label(&resource.annotation);
                    }
                }
            }
        });
        if !open && !snapshot {
            if self.closing {
                return;
            }
            if self.pairing.is_some() || self.pending.is_some() {
                self.closing = true;
                if let Some(old) = self.scope.clone() {
                    self.start(runtime, ctx, async move { old.revoke().await });
                }
            } else {
                *self = Self::default();
            }
        }
    }
}
