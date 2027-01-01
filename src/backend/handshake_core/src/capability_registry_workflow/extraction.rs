use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{
    registry_external_path, sha256_hex, validate_integrity, validate_schema, ApprovedRegistryExport,
    CapabilityRegistryDocument, CapabilityRegistryEntry, CapabilityRegistryWorkflowError as Error,
    CapabilityRegistryWorkflowResult as Result,
};
use crate::flight_recorder::{FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType};
use crate::llm::{
    BoundLlmModel, CompletionRequest, CompletionResponse, InvocationDrainOutcome, LlmError,
    LlmInvocationControl, ModelTier,
};
use crate::storage::artifacts::{
    ArtifactClassification, ArtifactLayer, ArtifactManifest, ArtifactPayloadKind,
};
use crate::storage::surreal::resource_authority::{
    AuthorizationDecision, AuthorizationRequest, ResourceAction, ResourceKind,
    RoleAuthorityAuthInput, WorkspaceArtifactPublicationPermit,
};
use crate::AppState;

const POINTER: &str = ".GOV/spec/SPEC_CURRENT.md";
const BASELINE: &str = "assets/capability_registry.json";
const ENGINES: &str = "src/backend/handshake_core/mechanical_engines.json";
const SCHEMA: &str = "src/backend/handshake_core/schemas/capability_registry.schema.json";
const CONFIGURATION_ENV: &str = "HANDSHAKE_CAPABILITY_REGISTRY_EXTRACTION_CONFIG";
/// A section up to this size is a passage as a whole; of a larger one, this much around the identifier.
const PASSAGE_BYTES: usize = 6000;
const INSTRUCTION: &str = r#"You maintain the capability registry of Handshake. A capability is a permission with an exact identifier. The product knows the identifier named at the end, and the published registry has no entry for it. Below are the passages of the specification that name it.
First collect the evidence: the text that names the identifier as what it is, and every rule in the passages that demands a value for its entry. A rule for "registry entries" in the same section as the identifier is such a rule. Copy each piece exactly from one line of the passages; at least one piece contains the identifier.
Then write the entry. Each value that the evidence demands for kind, section_ref, required_capabilities, default_governance_mode or risk_class is binding; a demanded section_ref goes before the number of the section in which the rule stands. Where nothing is demanded, follow the published entries that are most alike; section_ref is then the number of the section that defines the identifier. Write display_name and tags in the style of the published entries.
If the passages use the identifier only as something else than a capability or a registered engine, such as the name of a method, event or file, the entry is null.
Return JSON only: {"evidence":["..."],"entry":{...} or null}. The entry must be valid as CapabilityRegistryEntry of the registry schema.
"#;

/// The server configuration names exported copies of the complete inputs, each with its hash, as the publication does.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    sources: BTreeMap<String, ApprovedRegistryExport>,
    max_prompt_bytes: usize,
    max_output_tokens: u32,
    invocation_timeout_ms: u64,
    output_retention_ttl_days: u32,
}

#[derive(Default)]
pub(crate) struct InvocationRegistry {
    retained: Mutex<BTreeMap<Uuid, Arc<Invocation>>>,
}

impl std::fmt::Debug for InvocationRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.retained.lock() {
            Ok(retained) => formatter
                .debug_struct("RegistryExtractionInvocations")
                .field("retained_jobs", &retained.keys().collect::<Vec<_>>())
                .finish(),
            Err(_) => formatter.write_str("RegistryExtractionInvocations { custody: unknown }"),
        }
    }
}

struct Invocation {
    job_id: Uuid,
    control: LlmInvocationControl,
    observation: Mutex<InvocationObservation>,
}

struct InvocationObservation {
    provenance: Value,
    completion: Option<Arc<std::result::Result<CompletionResponse, LlmError>>>,
    drain: Option<InvocationDrainOutcome>,
    scope_ended_without_release: bool,
}

struct InvocationLease {
    registry: Arc<InvocationRegistry>,
    invocation: Arc<Invocation>,
    released: bool,
}

impl InvocationRegistry {
    fn retain(
        self: &Arc<Self>,
        job_id: Uuid,
        control: LlmInvocationControl,
        provenance: Value,
    ) -> Result<InvocationLease> {
        let mut retained = self
            .retained
            .lock()
            .map_err(|_| rejected("extraction_invocation_owner_unknown"))?;
        if retained.contains_key(&job_id) {
            return Err(rejected("extraction_prior_invocation_unsettled"));
        }
        let invocation = Arc::new(Invocation {
            job_id,
            control,
            observation: Mutex::new(InvocationObservation {
                provenance,
                completion: None,
                drain: None,
                scope_ended_without_release: false,
            }),
        });
        retained.insert(job_id, invocation.clone());
        Ok(InvocationLease {
            registry: self.clone(),
            invocation,
            released: false,
        })
    }
}

impl InvocationLease {
    fn release(mut self) -> Result<()> {
        let observed = self
            .invocation
            .observation
            .lock()
            .map_err(|_| rejected("extraction_invocation_owner_unknown"))?;
        if !matches!(
            observed.drain,
            Some(InvocationDrainOutcome::NeverSubmitted)
                | Some(InvocationDrainOutcome::LocalResourcesSettled { .. })
        ) {
            return Err(rejected("extraction_invocation_unsettled"));
        }
        let mut retained = self
            .registry
            .retained
            .lock()
            .map_err(|_| rejected("extraction_invocation_owner_unknown"))?;
        if !retained
            .get(&self.invocation.job_id)
            .is_some_and(|current| Arc::ptr_eq(current, &self.invocation))
        {
            return Err(rejected("extraction_invocation_owner_changed"));
        }
        retained.remove(&self.invocation.job_id);
        self.released = true;
        Ok(())
    }
}

impl Drop for InvocationLease {
    fn drop(&mut self) {
        if !self.released {
            self.invocation.control.cancel();
            let mut observed = self
                .invocation
                .observation
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            observed.scope_ended_without_release = true;
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    evidence: Vec<String>,
    entry: Option<CapabilityRegistryEntry>,
}

struct Inputs {
    configuration_path: PathBuf,
    configuration_hash: String,
    configuration: Configuration,
    bytes: BTreeMap<String, String>,
    /// The identities of the modules of the specification, in the order of its manifest.
    modules: Vec<String>,
}

fn rejected(category: &'static str) -> Error {
    Error::ApprovedInputMismatch { category }
}

fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|source| Error::ReadFile {
        path: path.to_owned(),
        source,
    })
}

fn parse<T: serde::de::DeserializeOwned>(path: &Path, bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|source| Error::JsonParse {
        path: path.to_owned(),
        source,
    })
}

fn encode(value: &impl serde::Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(value).map_err(|source| Error::JsonSerialize { source })
}

async fn artifact_operation<T, F>(state: &AppState, workspace: &str, operation: F) -> Result<T>
where
    T: Send + 'static,
    F: for<'tx> FnOnce(
            WorkspaceArtifactPublicationPermit<'tx>,
        )
            -> crate::storage::surreal::SurrealTransactionOperation<'tx, T, Error>
        + Send
        + 'static,
{
    let scope = crate::storage::surreal::current_record_user_scope()
        .ok_or_else(|| rejected("extraction_authenticated_scope_required"))?;
    if scope.workspace_id.as_deref() != Some(workspace) {
        return Err(rejected("extraction_workspace_authority"));
    }
    let credentials = RoleAuthorityAuthInput::new(
        scope.session_token,
        scope
            .channel_binding_hash
            .ok_or_else(|| rejected("extraction_channel_binding_required"))?,
    );
    let authority = state
        .surreal
        .capture_workspace_artifact_publication_authorization(
            Uuid::now_v7(),
            &state.capability_registry,
            credentials,
            workspace,
        )
        .await?;
    state
        .surreal
        .with_workspace_artifact_publication(&authority, operation)
        .await
}

impl Inputs {
    fn load(repo_root: &Path) -> Result<Self> {
        let selected = PathBuf::from(
            std::env::var_os(CONFIGURATION_ENV)
                .ok_or_else(|| rejected("extraction_server_configuration_required"))?,
        );
        if !selected.is_absolute() {
            return Err(rejected("extraction_server_configuration_required"));
        }
        let configuration_path = registry_external_path(Path::new(""), &selected)?;
        let parent = configuration_path
            .parent()
            .ok_or_else(|| rejected("extraction_server_configuration_required"))?;
        let configuration_bytes = read(&configuration_path)?;
        let configuration: Configuration = parse(&configuration_path, &configuration_bytes)?;
        if configuration.output_retention_ttl_days == 0 || configuration.invocation_timeout_ms == 0 {
            return Err(rejected("extraction_configuration_limits_required"));
        }
        let mut bytes = BTreeMap::new();
        for (identity, source) in &configuration.sources {
            let content = read(&registry_external_path(parent, &source.path)?)?;
            if sha256_hex(&content) != source.sha256 {
                return Err(rejected("extraction_source_drift"));
            }
            let text =
                String::from_utf8(content).map_err(|_| rejected("extraction_source_not_utf8"))?;
            bytes.insert(identity.clone(), text);
        }
        let source_json = |identity: &str| -> Result<Value> {
            let raw = bytes
                .get(identity)
                .ok_or_else(|| rejected("extraction_spec_source_missing"))?;
            parse(Path::new(identity), raw.as_bytes())
        };
        let pointer = source_json(POINTER)?;
        let manifest_id = pointer["current_spec"]["entrypoint_path"]
            .as_str()
            .ok_or_else(|| rejected("extraction_spec_pointer"))?;
        let manifest = source_json(manifest_id)?;
        let manifest_parent = manifest_id
            .rsplit_once('/')
            .ok_or_else(|| rejected("extraction_manifest_parent"))?
            .0;
        let mut modules = Vec::new();
        for module in manifest["modules"]
            .as_array()
            .filter(|modules| !modules.is_empty())
            .ok_or_else(|| rejected("extraction_spec_modules"))?
        {
            let relative = module["path"]
                .as_str()
                .ok_or_else(|| rejected("extraction_module_path"))?;
            let identity = format!("{manifest_parent}/{relative}");
            let source = configuration
                .sources
                .get(&identity)
                .ok_or_else(|| rejected("extraction_complete_spec_required"))?;
            if modules.contains(&identity)
                || Some(source.sha256.as_str()) != module["sha256"].as_str()
            {
                return Err(rejected("extraction_manifest_module_binding"));
            }
            modules.push(identity);
        }
        let inputs = Self {
            configuration_hash: sha256_hex(&configuration_bytes),
            configuration_path,
            configuration,
            bytes,
            modules,
        };
        inputs.recheck(repo_root)?;
        Ok(inputs)
    }

    /// The sources were read once and are kept. The configuration and the three files of the product must still be them.
    fn recheck(&self, repo_root: &Path) -> Result<()> {
        if sha256_hex(&read(&self.configuration_path)?) != self.configuration_hash {
            return Err(rejected("extraction_configuration_changed"));
        }
        for identity in [BASELINE, ENGINES, SCHEMA] {
            let source = self
                .configuration
                .sources
                .get(identity)
                .ok_or_else(|| rejected("extraction_dependency_missing"))?;
            let current = registry_external_path(repo_root, Path::new(identity))?;
            if sha256_hex(&read(&current)?) != source.sha256 {
                return Err(rejected("extraction_product_dependency_drift"));
            }
        }
        Ok(())
    }

    /// Every passage of the specification that names the identifier literally, with the number of mentions.
    fn passages(&self, capability_id: &str) -> (usize, String) {
        let (mut mentions, mut passages) = (0, String::new());
        for identity in &self.modules {
            let text = &self.bytes[identity];
            let mut ranges: Vec<(usize, usize)> = Vec::new();
            for (at, _) in text.match_indices(capability_id) {
                if !stands_alone(text, at, at + capability_id.len()) {
                    continue;
                }
                mentions += 1;
                let (start, end) = passage(text, at);
                match ranges.last_mut() {
                    Some(last) if start <= last.1 => last.1 = last.1.max(end),
                    _ => ranges.push((start, end)),
                }
            }
            for (start, end) in ranges {
                passages.push_str(&format!(
                    "Source {identity}, bytes {start} to {end}:\n{}\n\n",
                    &text[start..end]
                ));
            }
        }
        (mentions, passages)
    }
}

/// Whether the text from `start` to `end` is a whole identifier and no part of a longer one.
fn stands_alone(text: &str, start: usize, end: usize) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    let before = text[..start].chars().next_back();
    let mut after = text[end..].chars();
    let next = after.next();
    !before.is_some_and(|c| word(c) || c == '.' || c == ':')
        && !next.is_some_and(word)
        && !(matches!(next, Some('.' | ':')) && after.next().is_some_and(word))
}

/// The section around `at`, from its heading to the next one. Of a large section only the whole lines near `at`.
fn passage(text: &str, at: usize) -> (usize, usize) {
    let start = text[..at].rfind("\n#").map_or(0, |found| found + 1);
    let end = text[at..].find("\n#").map_or(text.len(), |found| at + found);
    if end - start <= PASSAGE_BYTES {
        return (start, end);
    }
    let bytes = text.as_bytes();
    let near = bytes[start..at]
        .iter()
        .enumerate()
        .rev()
        .skip(PASSAGE_BYTES / 2)
        .find(|(_, byte)| **byte == b'\n')
        .map_or(start, |(found, _)| start + found + 1);
    let far = (at + PASSAGE_BYTES / 2).min(end);
    let far = bytes[far..end]
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(end, |found| far + found);
    (near, far)
}

async fn authorize(state: &AppState, workspace: &str) -> Result<AuthorizationDecision> {
    let scope = crate::storage::surreal::current_record_user_scope()
        .ok_or_else(|| rejected("extraction_authenticated_scope_required"))?;
    if scope.workspace_id.as_deref() != Some(workspace)
        || scope.capability_id != "fs.write"
        || !matches!(
            scope.action,
            ResourceAction::Create | ResourceAction::Update
        )
    {
        return Err(rejected("extraction_workspace_authority"));
    }
    let write = state
        .surreal
        .authorize_protected_resource(AuthorizationRequest {
            session_token: scope.session_token.clone(),
            channel_binding_hash: scope.channel_binding_hash.clone(),
            capability_id: scope.capability_id,
            resource_kind: ResourceKind::Workspace,
            external_resource_id: workspace.to_owned(),
            action: scope.action,
        })
        .await?;
    if write.capability_profile_id != "Operator"
        || write.session_id != scope.session_id
        || write.resource_id != scope.resource_id
        || Some(write.grant_id.as_str()) != scope.grant_id.as_deref()
    {
        return Err(rejected("extraction_current_writer_required"));
    }
    let read = state
        .surreal
        .authorize_protected_resource(AuthorizationRequest {
            session_token: scope.session_token,
            channel_binding_hash: scope.channel_binding_hash,
            capability_id: "fs.read".into(),
            resource_kind: ResourceKind::Workspace,
            external_resource_id: workspace.to_owned(),
            action: ResourceAction::Read,
        })
        .await?;
    if read.account_id != write.account_id
        || read.principal_id != write.principal_id
        || read.session_id != write.session_id
        || read.access_space_id != write.access_space_id
        || read.resource_id != write.resource_id
        || read.capability_profile_id != "Operator"
    {
        return Err(rejected("extraction_current_reader_required"));
    }
    for capability in state
        .capability_registry
        .required_capabilities_for_job_request("workflow_run", "capability_registry_build")
        .map_err(|_| rejected("extraction_capability_profile"))?
    {
        if !state
            .capability_registry
            .profile_can(&write.capability_profile_id, &capability)
            .map_err(|_| rejected("extraction_capability_profile"))?
        {
            return Err(rejected("extraction_capability_profile"));
        }
    }
    Ok(write)
}

async fn write_candidates(
    state: &AppState,
    workspace: &str,
    job_id: Uuid,
    inputs: &Inputs,
    outputs: Vec<(String, Vec<u8>)>,
) -> Result<BTreeMap<String, (ArtifactManifest, PathBuf)>> {
    let retention = inputs.configuration.output_retention_ttl_days;
    artifact_operation(state, workspace, move |permit| {
        Box::pin(async move {
            let mut result = BTreeMap::new();
            for (name, payload) in outputs {
                let artifact_id = Uuid::now_v7();
                let manifest = ArtifactManifest {
                    artifact_id,
                    layer: ArtifactLayer::L3,
                    kind: ArtifactPayloadKind::Report,
                    mime: "application/json".into(),
                    filename_hint: Some(name.clone()),
                    created_at: chrono::Utc::now(),
                    created_by_job_id: Some(job_id),
                    source_entity_refs: Vec::new(),
                    source_artifact_refs: Vec::new(),
                    content_hash: sha256_hex(&payload),
                    size_bytes: payload.len() as u64,
                    classification: ArtifactClassification::High,
                    exportable: false,
                    retention_ttl_days: Some(retention),
                    pinned: None,
                    hash_basis: None,
                    hash_exclude_paths: Vec::new(),
                };
                let persisted = permit
                    .persist_file_artifact_owned(&manifest, &payload)
                    .map_err(|error| Error::Usage {
                        usage: format!("registry candidate artifact write failed: {error}"),
                    })?;
                permit.register_persisted_artifact(&persisted).await?;
                let path = crate::storage::artifacts::artifact_root_dir(
                    permit.managed_root(),
                    manifest.layer,
                    artifact_id,
                )
                .join("payload");
                result.insert(name, (manifest, path));
            }
            Ok(result)
        })
    })
    .await
}

async fn record(
    state: &AppState,
    trace_id: Uuid,
    job_id: Uuid,
    workflow_id: Uuid,
    workspace: &str,
    authority: &AuthorizationDecision,
    model_id: &str,
    mut payload: Value,
) -> Result<()> {
    payload["owner_account_id"] = json!(authority.account_id);
    payload["actor_principal_id"] = json!(authority.principal_id);
    payload["authenticated_session_id"] = json!(authority.session_id);
    payload["access_space_id"] = json!(authority.access_space_id);
    payload["workspace_id"] = json!(workspace);
    payload["policy_decision"] = json!(authority);
    state
        .flight_recorder
        .record_event(
            FlightRecorderEvent::new(
                FlightRecorderEventType::System,
                FlightRecorderActor::System,
                trace_id,
                payload,
            )
            .with_actor_id(super::REGISTRY_WORKFLOW_ACTOR_ID)
            .with_wsids(vec![workspace.to_owned()])
            .with_job_id(job_id.to_string())
            .with_workflow_id(workflow_id.to_string())
            .with_model_id(model_id)
            .with_policy_decision(authority.decision_id.clone()),
        )
        .await
        .map_err(|error| Error::FlightRecorderRecordEvent {
            message: error.to_string(),
        })
}

fn invocation_deadline(timeout_ms: u64) -> Result<tokio::time::Instant> {
    std::time::Instant::now()
        .checked_add(Duration::from_millis(timeout_ms))
        .filter(|_| timeout_ms > 0)
        .map(tokio::time::Instant::from_std)
        .ok_or_else(|| rejected("extraction_invocation_deadline_invalid"))
}

async fn complete_owned(
    state: &AppState,
    request: CompletionRequest,
    binding: &BoundLlmModel,
    timeout_ms: u64,
    job_id: Uuid,
    workflow_id: Uuid,
    workspace: &str,
    authority: &AuthorizationDecision,
    provenance: Value,
) -> Result<CompletionResponse> {
    let deadline = invocation_deadline(timeout_ms)?;
    let trace_id = request.trace_id;
    let model_id = request.model_id.clone();
    let (future, control) = state
        .llm_client
        .clone()
        .owned_completion_with_binding(request, binding.clone(), deadline)
        .into_parts();
    let lease =
        state
            .session_registry
            .registry_extractions
            .retain(job_id, control.clone(), provenance)?;
    let completion = Arc::new(future.await);
    lease
        .invocation
        .observation
        .lock()
        .map_err(|_| rejected("extraction_invocation_owner_unknown"))?
        .completion = Some(completion.clone());
    let drain = control.drain().await;
    let mut receipt = {
        let mut observed = lease
            .invocation
            .observation
            .lock()
            .map_err(|_| rejected("extraction_invocation_owner_unknown"))?;
        observed.drain = Some(drain.clone());
        observed.provenance.clone()
    };
    receipt["event"] = json!("capability_registry_extract_invocation_observed");
    receipt["timeout_ms"] = json!(timeout_ms);
    receipt["drain"] = json!(format!("{drain:?}"));
    receipt["resource_settlements"] = json!(control
        .resource_settlements()
        .into_iter()
        .map(|(id, settled)| json!({"activity_id": id.get(), "settled": settled.is_some()}))
        .collect::<Vec<_>>());
    receipt["completion"] = match completion.as_ref() {
        Ok(response) => json!({"response_sha256": sha256_hex(response.text.as_bytes()),
            "usage": response.usage, "latency_ms": response.latency_ms}),
        Err(error) => json!({"error": error.to_string()}),
    };
    record(
        state,
        trace_id,
        job_id,
        workflow_id,
        workspace,
        authority,
        &model_id,
        receipt,
    )
    .await?;
    if matches!(drain, InvocationDrainOutcome::Unknown { .. }) {
        return Err(rejected("extraction_invocation_unsettled"));
    }
    let late = matches!(
        drain,
        InvocationDrainOutcome::LocalResourcesSettled {
            deadline_exceeded: true,
            ..
        }
    );
    lease.release()?;
    if late {
        return Err(rejected("extraction_invocation_settled_after_deadline"));
    }
    state
        .llm_client
        .revalidate_model_binding(binding)
        .map_err(|_| rejected("extraction_model_binding_changed"))?;
    match completion.as_ref() {
        Ok(response) => Ok(response.clone()),
        Err(error) => Err(Error::Usage {
            usage: format!("registry extraction model call failed: {error}"),
        }),
    }
}

pub(crate) async fn prepare(
    state: &AppState,
    repo_root: &Path,
    job_id: Uuid,
    workflow_id: Uuid,
    trace_id: Uuid,
    workspace: &str,
) -> Result<Value> {
    let authority = authorize(state, workspace).await?;
    let inputs = Inputs::load(repo_root)?;
    let binding = state
        .llm_client
        .bind_selected_model(invocation_deadline(
            inputs.configuration.invocation_timeout_ms,
        )?)
        .await
        .map_err(|error| Error::Usage {
            usage: format!("registry extraction model binding unavailable: {error}"),
        })?;
    let model_id = binding.profile().model_id.clone();
    if model_id.trim().is_empty() {
        return Err(rejected("extraction_configured_model_required"));
    }
    if binding.profile().model_tier == ModelTier::Cloud {
        return Err(rejected(
            "extraction_cloud_classification_projection_and_consent_required",
        ));
    }
    let context = binding.profile().max_context_tokens as usize;
    if inputs.configuration.max_output_tokens == 0
        || inputs.configuration.max_prompt_bytes == 0
        || inputs
            .configuration
            .max_prompt_bytes
            .checked_add(inputs.configuration.max_output_tokens as usize)
            .map_or(true, |budget| budget > context)
    {
        return Err(rejected("extraction_context_budget"));
    }
    let schema: Value = parse(Path::new(SCHEMA), inputs.bytes[SCHEMA].as_bytes())?;
    let baseline: CapabilityRegistryDocument =
        parse(Path::new(BASELINE), inputs.bytes[BASELINE].as_bytes())?;
    validate_schema(
        &schema,
        &serde_json::to_value(&baseline).map_err(|source| Error::JsonSerialize { source })?,
    )?;
    validate_integrity(&baseline)?;
    let mut entries: BTreeMap<_, _> = baseline
        .entries
        .iter()
        .map(|entry| (entry.capability_id.clone(), entry.clone()))
        .collect();
    let dependencies: BTreeMap<_, _> = inputs
        .configuration
        .sources
        .iter()
        .map(|(identity, source)| (identity.clone(), source.sha256.clone()))
        .collect();
    let common = format!(
        "{INSTRUCTION}Registry schema:\n{}\nPublished registry:\n{}\nMechanical engines:\n{}\n",
        inputs.bytes[SCHEMA], inputs.bytes[BASELINE], inputs.bytes[ENGINES]
    );
    // The product lists its permissions; the specification says what each one is. One that the specification does not
    // name gets no entry: nothing authorizes it.
    let known: std::collections::BTreeSet<&String> = state
        .capability_registry
        .axes()
        .iter()
        .chain(state.capability_registry.ids())
        .filter(|capability_id| !entries.contains_key(*capability_id))
        .collect();
    let mut receipts = Vec::new();
    let mut without_entry = BTreeMap::new();
    for capability_id in known {
        let (mentions, passages) = inputs.passages(capability_id);
        if mentions == 0 {
            without_entry.insert(capability_id.clone(), "the specification does not name it");
            continue;
        }
        let current = authorize(state, workspace).await?;
        if current.account_id != authority.account_id
            || current.principal_id != authority.principal_id
            || current.session_id != authority.session_id
            || current.access_space_id != authority.access_space_id
            || current.grant_id != authority.grant_id
            || current.resource_id != authority.resource_id
        {
            return Err(rejected("extraction_authority_changed"));
        }
        inputs.recheck(repo_root)?;
        let prompt = format!("{common}Passages:\n{passages}Identifier: {capability_id}\n");
        if prompt.len() > inputs.configuration.max_prompt_bytes {
            return Err(rejected("extraction_prompt_budget"));
        }
        let sequence = receipts.len();
        let mut receipt = json!({
            "event": "capability_registry_extract_started", "sequence": sequence,
            "model_id": model_id, "prompt_sha256": sha256_hex(prompt.as_bytes()),
            "model_binding": binding.provenance(),
            "job_id": job_id, "workflow_id": workflow_id, "trace_id": trace_id,
            "capability_id": capability_id, "mentions": mentions,
            "passages_sha256": sha256_hex(passages.as_bytes()), "input_hashes": dependencies,
            "configuration_sha256": inputs.configuration_hash, "published": false,
        });
        record(
            state,
            trace_id,
            job_id,
            workflow_id,
            workspace,
            &current,
            &model_id,
            receipt.clone(),
        )
        .await?;
        let response = complete_owned(
            state,
            CompletionRequest::new(trace_id, prompt, model_id.clone())
                .with_max_tokens(inputs.configuration.max_output_tokens)
                .with_temperature(0.0),
            &binding,
            inputs.configuration.invocation_timeout_ms,
            job_id,
            workflow_id,
            workspace,
            &current,
            receipt.clone(),
        )
        .await?;
        let current = authorize(state, workspace).await?;
        let response_name = format!("response-{sequence:06}.json");
        let response_artifacts = write_candidates(
            state,
            workspace,
            job_id,
            &inputs,
            vec![(response_name.clone(), response.text.as_bytes().to_vec())],
        )
        .await?;
        let (response_manifest, response_path) = &response_artifacts[&response_name];
        receipt["event"] = json!("capability_registry_extract_completed");
        receipt["response_sha256"] = json!(sha256_hex(response.text.as_bytes()));
        receipt["response_artifact_id"] = json!(response_manifest.artifact_id);
        receipt["token_usage"] = json!(response.usage);
        receipt["latency_ms"] = json!(response.latency_ms);
        record(
            state,
            trace_id,
            job_id,
            workflow_id,
            workspace,
            &current,
            &model_id,
            receipt.clone(),
        )
        .await?;
        let proposal: Proposal = parse(response_path, response.text.as_bytes())?;
        receipt["evidence"] = json!(proposal.evidence);
        receipts.push(receipt);
        let Some(entry) = proposal.entry else {
            without_entry.insert(
                capability_id.clone(),
                "the specification uses the name for something else",
            );
            continue;
        };
        if !proposal
            .evidence
            .iter()
            .any(|quote| quote.contains(capability_id.as_str()))
            || !proposal
                .evidence
                .iter()
                .all(|quote| !quote.trim().is_empty() && passages.contains(quote.as_str()))
        {
            return Err(rejected("extraction_source_evidence_required"));
        }
        if &entry.capability_id != capability_id {
            return Err(rejected("extraction_conflicting_entry"));
        }
        if entry
            .required_capabilities
            .iter()
            .any(|capability| !state.capability_registry.is_valid(capability))
        {
            return Err(rejected("extraction_unknown_required_capability"));
        }
        entries.insert(capability_id.clone(), entry);
    }
    let current = authorize(state, workspace).await?;
    inputs.recheck(repo_root)?;
    let draft = CapabilityRegistryDocument {
        entries: entries.into_values().collect(),
    };
    validate_schema(
        &schema,
        &serde_json::to_value(&draft).map_err(|source| Error::JsonSerialize { source })?,
    )?;
    validate_integrity(&draft)?;
    let draft_bytes = encode(&draft)?;
    let draft_hash = sha256_hex(&draft_bytes);
    let added: Vec<_> = draft
        .entries
        .iter()
        .filter(|entry| !baseline.entries.contains(entry))
        .collect();
    let diff = json!({
        "schema": "wp012.auth_mapping_registry_proposal_diff@1",
        "baseline": { "registry_path": BASELINE, "sha256": dependencies[BASELINE], "entry_count": baseline.entries.len() },
        "draft": { "path": "capability_registry_draft.json", "sha256": draft_hash, "entry_count": draft.entries.len() },
        "mechanical_engines": { "path": ENGINES, "sha256": dependencies[ENGINES] },
        "registry_schema": { "path": SCHEMA, "sha256": dependencies[SCHEMA] },
        "added": added, "removed": [], "changed": [],
    });
    let diff_bytes = encode(&diff)?;
    let provenance = json!({
        "model_id": model_id, "configuration_sha256": inputs.configuration_hash,
        "model_binding": binding.provenance(),
        "input_hashes": dependencies, "extractions": receipts, "without_entry": without_entry,
        "draft_sha256": draft_hash, "diff_sha256": sha256_hex(&diff_bytes),
    });
    let provenance_bytes = encode(&provenance)?;
    let artifacts = write_candidates(
        state,
        workspace,
        job_id,
        &inputs,
        vec![
            ("capability_registry_draft.json".into(), draft_bytes),
            ("capability_registry_diff.json".into(), diff_bytes.clone()),
            (
                "capability_registry_extraction.json".into(),
                provenance_bytes.clone(),
            ),
        ],
    )
    .await?;
    let (draft_manifest, draft_path) = &artifacts["capability_registry_draft.json"];
    let (diff_manifest, diff_path) = &artifacts["capability_registry_diff.json"];
    let (provenance_manifest, provenance_path) = &artifacts["capability_registry_extraction.json"];
    let outcome = json!({
        "event": "capability_registry_extraction_prepared", "model_id": model_id,
        "draft_path": draft_path, "diff_path": diff_path, "provenance_path": provenance_path,
        "draft_artifact_id": draft_manifest.artifact_id, "diff_artifact_id": diff_manifest.artifact_id,
        "provenance_artifact_id": provenance_manifest.artifact_id,
        "draft_sha256": draft_hash, "diff_sha256": sha256_hex(&diff_bytes),
        "capability_registry_version": draft_hash, "configuration_sha256": inputs.configuration_hash,
        "input_hashes": dependencies, "extraction_count": receipts.len(), "without_entry": without_entry,
        "provenance_sha256": sha256_hex(&provenance_bytes),
        "human_actual_diff_reviewed": false, "published": false, "publication_receipt_confirmed": false,
    });
    record(
        state,
        trace_id,
        job_id,
        workflow_id,
        workspace,
        &current,
        &model_id,
        outcome.clone(),
    )
    .await?;
    Ok(outcome)
}
