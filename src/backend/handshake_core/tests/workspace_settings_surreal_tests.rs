#![cfg(all(feature = "test-utils", feature = "surreal-test-support"))]

#[path = "large_stack_support/mod.rs"]
#[allow(dead_code)]
mod large_stack_support;

use std::future::Future;

use handshake_core::{
    storage::surreal::{
        bootstrap_schema, bootstrap_workspace_settings_schema,
        resource_authority::{ResourceAction, ResourceKind},
        workspace_settings_test_event_count,
        workspace_settings_test_seed_legacy_unscoped_row, SurrealStorage, SurrealStorageConfig,
        SurrealWorkspaceSettingsError, SurrealWorkspaceSettingsState, SurrealWorkspaceSettingsStore,
        SurrealWorkspaceSettingsWrite, DEFAULT_SHUTDOWN_WAIT,
    },
    swarm_orchestration::resource_scope::{
        AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, OwnerAccountId, ResourceScope,
        WorkspaceScopeRef,
    },
    test_harness::crdt_workspace::{AuthenticatedModelLaneFixture, AuthenticatedModelLaneIdentity},
};
use large_stack_support::{run_on_large_stack, Flavor};
use serde_json::{json, Value};
use tempfile::TempDir;
use uuid::Uuid;

#[test]
fn provider_uses_canonical_kernel_event_ledger_not_a_parallel_audit_island() {
    let provider = include_str!("../src/storage/surreal/workspace_settings.rs");
    let schema = include_str!("../src/storage/surreal/workspace_settings_schema.surql");
    assert!(!provider.contains("workspace_settings_event_ledger"));
    assert!(!schema.contains("DEFINE TABLE OVERWRITE workspace_settings_event_ledger"));
    assert!(provider.contains("CREATE type::record('kernel_event_ledger'"));
    assert!(schema.contains("TYPE record<kernel_event_ledger>"));
    for field in [
        "owner_account_id",
        "actor_principal_id",
        "authenticated_session_id",
        "access_space_id",
        "workspace_id",
    ] {
        assert!(provider.contains(field), "provider omitted {field}");
        assert!(schema.contains(field), "schema omitted {field}");
    }
}

type SettingsResult<T> = Result<T, SurrealWorkspaceSettingsError>;

/// The settings store, called as the product's route calls it: as the signed-in user of the shared
/// authenticated fixture, with the Workspace Update operation to save and the Workspace Read operation to read.
struct SignedInStore {
    inner: SurrealWorkspaceSettingsStore,
    fixture: AuthenticatedModelLaneFixture,
}

impl SignedInStore {
    fn identity(&self) -> &AuthenticatedModelLaneIdentity {
        &self.fixture.identity
    }

    async fn with_update<T>(&self, operation: impl Future<Output = T>) -> T {
        self.fixture
            .operation(ResourceKind::Workspace, &self.identity().workspace_id, ResourceAction::Update, "fs.write")
            .await
            .expect("Workspace Update operation")
            .run(async { Ok(operation.await) })
            .await
            .expect("run as the signed-in user")
    }

    async fn save(
        &self,
        scope: &ResourceScope,
        workspace_id: &str,
        write: SurrealWorkspaceSettingsWrite,
    ) -> SettingsResult<SurrealWorkspaceSettingsState> {
        self.with_update(self.inner.save(scope, workspace_id, write)).await
    }

    async fn get(
        &self,
        scope: &ResourceScope,
        workspace_id: &str,
    ) -> SettingsResult<Option<SurrealWorkspaceSettingsState>> {
        self.fixture
            .workspace_read()
            .await
            .expect("Workspace Read operation")
            .run(async { Ok(self.inner.get(scope, workspace_id).await) })
            .await
            .expect("run as the signed-in user")
    }
}

/// Runs `statement` as the database owner, unless the call is inside the operation of a signed-in user.
async fn owner_query(storage: &SurrealStorage, statement: &'static str) -> Vec<surrealdb::types::Value> {
    storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<surrealdb::types::Value, _>(statement, ())
                    .await
            })
        })
        .await
        .expect("query the store")
}

/// Runs `statement` as the signed-in user of `fixture`, in the Workspace Read operation.
async fn signed_in_query(
    storage: &SurrealStorage,
    fixture: &AuthenticatedModelLaneFixture,
    statement: &'static str,
) -> Vec<surrealdb::types::Value> {
    fixture
        .workspace_read()
        .await
        .expect("Workspace Read operation")
        .run(async { Ok(owner_query(storage, statement).await) })
        .await
        .expect("run as the signed-in user")
}

fn settings(theme: &str) -> Value {
    json!({
        "schema_id": "hsk.workspace_settings_state@1",
        "theme": theme,
        "custom_theme_tokens": {},
        "keybindings": {
            "app.quick_switcher.open": "Mod-k",
            "app.command_palette.open": "Mod-Shift-p"
        },
        "settings": {
            "view_mode": "NSFW",
            "swarm_board_default_open": false,
            "swarm_max_actions_per_frame": 2,
            "swarm_model_sessions_max_concurrent": 1
        }
    })
}

async fn open_store(
    directory: &TempDir,
) -> (
    SurrealStorageConfig,
    SurrealStorage,
    SignedInStore,
) {
    let namespace = format!("hs_test_ns_{}", Uuid::now_v7().simple());
    let database = format!("hs_test_db_{}", Uuid::now_v7().simple());
    let config = SurrealStorageConfig::for_test_scope(
        directory.path().join("mt021-surreal"),
        &namespace,
        &database,
        DEFAULT_SHUTDOWN_WAIT,
    )
    .expect("surreal config");
    let storage = SurrealStorage::open(config.clone())
        .await
        .expect("open embedded SurrealDB");
    bootstrap_schema(&storage).await.expect("bootstrap the base schema");
    let fixture = AuthenticatedModelLaneFixture::create(&storage, "workspace-settings", &[])
        .await
        .expect("signed-in Owner with a workspace");
    let inner = SurrealWorkspaceSettingsStore::initialize(storage.clone())
        .await
        .expect("initialize workspace settings schema");
    (config, storage, SignedInStore { inner, fixture })
}

#[test]
fn same_scope_generation_idempotency_and_restart_are_durable() {
    run_on_large_stack("same_scope_generation_idempotency_and_restart_are_durable", Flavor::CurrentThread, same_scope_generation_idempotency_and_restart_are_durable_body);
}

async fn same_scope_generation_idempotency_and_restart_are_durable_body() {
    let directory = TempDir::new().expect("tempdir");
    let (config, storage, store) = open_store(&directory).await;
    let scope = store.identity().scope.clone();
    let workspace_id = store.identity().workspace_id.clone();
    let workspace_id = workspace_id.as_str();

    assert!(store
        .get(&scope, workspace_id)
        .await
        .expect("empty read")
        .is_none());

    let first = store
        .save(
            &scope,
            workspace_id,
            SurrealWorkspaceSettingsWrite {
                settings_state: settings("dark"),
                expected_generation: Some(0),
                idempotency_key: "request-1".to_owned(),
            },
        )
        .await
        .expect("first save");
    assert_eq!(first.generation, 1);
    assert_eq!(first.settings_state["theme"], "dark");

    let replay = store
        .save(
            &scope,
            workspace_id,
            SurrealWorkspaceSettingsWrite {
                settings_state: settings("dark"),
                expected_generation: Some(0),
                idempotency_key: "request-1".to_owned(),
            },
        )
        .await
        .expect("idempotent replay");
    assert_eq!(replay.generation, 1);
    assert_eq!(replay.event_ledger_event_id, first.event_ledger_event_id);
    assert_eq!(
        workspace_settings_test_event_count(&storage, &scope, workspace_id)
            .await
            .expect("event count"),
        1
    );

    let stale = store
        .save(
            &scope,
            workspace_id,
            SurrealWorkspaceSettingsWrite {
                settings_state: settings("light"),
                expected_generation: Some(0),
                idempotency_key: "request-stale".to_owned(),
            },
        )
        .await
        .expect_err("stale generation must fail");
    assert!(matches!(
        stale,
        SurrealWorkspaceSettingsError::StaleGeneration {
            expected: 0,
            actual: 1
        }
    ));
    assert_eq!(
        workspace_settings_test_event_count(&storage, &scope, workspace_id)
            .await
            .expect("event count after stale save"),
        1
    );

    let second = store
        .save(
            &scope,
            workspace_id,
            SurrealWorkspaceSettingsWrite {
                settings_state: settings("light"),
                expected_generation: Some(1),
                idempotency_key: "request-2".to_owned(),
            },
        )
        .await
        .expect("second save");
    assert_eq!(second.generation, 2);
    assert_ne!(second.event_ledger_event_id, first.event_ledger_event_id);

    let identity = store.identity().clone();
    drop(store);
    storage.shutdown().await.expect("shutdown embedded store");
    let reopened = SurrealStorage::open(config)
        .await
        .expect("reopen same namespace/database");
    let inner = SurrealWorkspaceSettingsStore::initialize(reopened.clone())
        .await
        .expect("recheck schema state");
    let fixture = AuthenticatedModelLaneFixture::attach(identity, &reopened)
        .await
        .expect("the same session after the restart");
    let reopened_store = SignedInStore { inner, fixture };
    let loaded = reopened_store
        .get(&scope, workspace_id)
        .await
        .expect("post-restart read")
        .expect("settings remain durable");
    assert_eq!(loaded.generation, 2);
    assert_eq!(loaded.settings_state["theme"], "light");
    assert_eq!(loaded.event_ledger_event_id, second.event_ledger_event_id);
    reopened.shutdown().await.expect("shutdown reopened store");
}

#[test]
fn every_single_scope_field_mismatch_fails_closed_without_identifier_leakage() {
    run_on_large_stack("every_single_scope_field_mismatch_fails_closed_without_identifier_leakage", Flavor::CurrentThread, every_single_scope_field_mismatch_fails_closed_without_identifier_leakage_body);
}

async fn every_single_scope_field_mismatch_fails_closed_without_identifier_leakage_body() {
    let directory = TempDir::new().expect("tempdir");
    let (_, storage, store) = open_store(&directory).await;
    let scope = store.identity().scope.clone();
    let workspace_id = store.identity().workspace_id.clone();
    let workspace_id = workspace_id.as_str();
    store
        .save(
            &scope,
            workspace_id,
            SurrealWorkspaceSettingsWrite {
                settings_state: settings("dark"),
                expected_generation: Some(0),
                idempotency_key: "scope-fixture".to_owned(),
            },
        )
        .await
        .expect("fixture save");

    // Without a filter only the read rule of the table decides: its own user sees the row, another user does not.
    const ROWS: &str = "SELECT * FROM workspace_settings_authority;";
    let other = AuthenticatedModelLaneFixture::create(&storage, "workspace-settings-other", &[])
        .await
        .expect("second signed-in Owner in the same store");
    assert_eq!(signed_in_query(&storage, &store.fixture, ROWS).await.len(), 1);
    assert!(signed_in_query(&storage, &other, ROWS).await.is_empty());

    let mut owner = scope.clone();
    owner.owner_account_id = OwnerAccountId::from_uuid(Uuid::now_v7());
    let mut actor = scope.clone();
    actor.actor_principal_id = ActorPrincipalId::from_uuid(Uuid::now_v7());
    let mut session = scope.clone();
    session.authenticated_session = Some(AuthenticatedSessionRef::from_uuid(Uuid::now_v7()));
    let mut access_space = scope.clone();
    access_space.access_space = Some(AccessSpaceRef::from_uuid(Uuid::now_v7()));

    // Reading does not ask for the login that wrote the row, so another login id finds the same settings. Saving
    // does: see `save_without_the_signed_in_user_of_this_scope_is_refused_and_writes_nothing`.
    for found in [
        store.get(&session, workspace_id).await,
        store.inner.get(&session, workspace_id).await,
    ] {
        assert_eq!(found.expect("read from another login").expect("the same settings").generation, 1);
    }

    for mismatch in [&owner, &actor, &access_space] {
        assert!(store
            .get(mismatch, workspace_id)
            .await
            .expect("mismatched read fails closed as not visible")
            .is_none());
        // The owner bypasses the permissions of the table, so here the query alone must refuse.
        assert!(store
            .inner
            .get(mismatch, workspace_id)
            .await
            .expect("mismatched owner read fails closed as not visible")
            .is_none());
    }

    let mut workspace = scope.clone();
    workspace.workspace = Some(WorkspaceScopeRef::new("workspace-b").expect("workspace scope"));
    assert!(matches!(
        store.get(&workspace, workspace_id).await,
        Err(SurrealWorkspaceSettingsError::WorkspaceScopeMismatch)
    ));

    let mut incomplete = scope.clone();
    incomplete.authenticated_session = None;
    assert!(matches!(
        store.get(&incomplete, workspace_id).await,
        Err(SurrealWorkspaceSettingsError::IncompleteScope)
    ));

    let unchanged = store
        .get(&scope, workspace_id)
        .await
        .expect("same-scope read")
        .expect("same-scope row remains");
    assert_eq!(unchanged.generation, 1);
    assert_eq!(
        workspace_settings_test_event_count(&storage, &scope, workspace_id)
            .await
            .expect("event count"),
        1
    );
    storage.shutdown().await.expect("shutdown");
}

#[test]
fn a_new_login_continues_the_settings_of_the_same_person_and_nobody_else_reads_them() {
    run_on_large_stack("a_new_login_continues_the_settings_of_the_same_person_and_nobody_else_reads_them", Flavor::CurrentThread, a_new_login_continues_the_settings_of_the_same_person_and_nobody_else_reads_them_body);
}

/// Red at the state before this change: a new login read no settings and its first save started at generation 1. The
/// checks on the other person and on the withdrawn right go red if the read rule lost more than the login.
async fn a_new_login_continues_the_settings_of_the_same_person_and_nobody_else_reads_them_body() {
    const ROWS: &str = "SELECT * FROM workspace_settings_authority;";
    const GENERATIONS: &str = "SELECT VALUE generation FROM workspace_settings_authority ORDER BY generation;";
    async fn save(
        store: &SignedInStore, theme: &str, expected: i64, key: &str,
    ) -> SettingsResult<SurrealWorkspaceSettingsState> {
        store.save(&store.identity().scope, &store.identity().workspace_id, SurrealWorkspaceSettingsWrite {
            settings_state: settings(theme),
            expected_generation: Some(expected),
            idempotency_key: key.to_owned(),
        }).await
    }
    async fn read(store: &SignedInStore) -> Option<(i64, Value)> {
        store.get(&store.identity().scope, &store.identity().workspace_id).await.expect("read the settings")
            .map(|state| (state.generation, state.settings_state["theme"].clone()))
    }

    let directory = TempDir::new().expect("tempdir");
    let (_, storage, first) = open_store(&directory).await;
    save(&first, "dark", 0, "first").await.expect("first save");
    save(&first, "light", 1, "second").await.expect("second save");

    let second = SignedInStore {
        inner: first.inner.clone(),
        fixture: first.fixture.log_in_again().await.expect("logout and login"),
    };
    assert_ne!(second.identity().session_id, first.identity().session_id);
    assert_eq!(read(&second).await, Some((2, json!("light"))), "the settings of the earlier login");
    assert!(matches!(
        save(&second, "dark", 0, "from-zero").await,
        Err(SurrealWorkspaceSettingsError::StaleGeneration { expected: 0, actual: 2 })
    ));
    assert_eq!(save(&second, "dark", 2, "third").await.expect("the first save of the new login").generation, 3);
    assert_eq!(read(&second).await, Some((3, json!("dark"))));
    assert_eq!(
        owner_query(&storage, GENERATIONS).await,
        [2_i64, 3].map(surrealdb::types::SurrealValue::into_value),
        "the row of the earlier login stays as it was"
    );

    let third = SignedInStore {
        inner: first.inner.clone(),
        fixture: second.fixture.log_in_again().await.expect("logout and login"),
    };
    assert_eq!(read(&third).await, Some((3, json!("dark"))), "the newest of two earlier rows");

    // Another person of the same account and access space, who may read and update the same workspace.
    let other = SignedInStore {
        inner: first.inner.clone(),
        fixture: third.fixture.colleague("colleague").await.expect("second person"),
    };
    third.fixture
        .grant_to(&other.fixture, ResourceKind::Workspace, &third.identity().workspace_id,
            &[ResourceAction::Read, ResourceAction::Update])
        .await
        .expect("the colleague may read and update the workspace");
    assert_eq!(read(&other).await, None);
    assert!(signed_in_query(&storage, &other.fixture, ROWS).await.is_empty());
    assert_eq!(save(&other, "light", 0, "own").await.expect("the colleague's own settings").generation, 1);
    assert_eq!(read(&other).await, Some((1, json!("light"))));
    assert_eq!(read(&third).await, Some((3, json!("dark"))), "untouched by the colleague");

    // Every right to read the workspace ends; the right to update it stays, so the operation below still runs.
    let narrowed = owner_query(
        &storage,
        "UPDATE resource_grants SET actions = ['update'] WHERE resource_id.resource_kind = 'workspace' RETURN VALUE id;",
    )
    .await;
    assert!(narrowed.len() >= 2, "both people held a right");
    let hidden = third
        .with_update(third.inner.get(&third.identity().scope, &third.identity().workspace_id))
        .await
        .expect("the read runs");
    assert!(hidden.is_none(), "without the right to read, the own settings are hidden too");
    storage.shutdown().await.expect("shutdown");
}

#[test]
fn two_logins_of_one_person_never_replace_a_save_that_the_other_has_not_read() {
    run_on_large_stack("two_logins_of_one_person_never_replace_a_save_that_the_other_has_not_read", Flavor::CurrentThread, two_logins_of_one_person_never_replace_a_save_that_the_other_has_not_read_body);
}

/// The first part goes red if the save compares only with the row of its own login. The second part goes red if two
/// saves that overlap both commit; whether they overlap is up to the scheduler, the outcome must be the same.
async fn two_logins_of_one_person_never_replace_a_save_that_the_other_has_not_read_body() {
    fn write(theme: &str, expected: i64, key: &str) -> SurrealWorkspaceSettingsWrite {
        SurrealWorkspaceSettingsWrite {
            settings_state: settings(theme),
            expected_generation: Some(expected),
            idempotency_key: key.to_owned(),
        }
    }
    async fn save(
        store: &SignedInStore, theme: &str, expected: i64, key: &str,
    ) -> SettingsResult<SurrealWorkspaceSettingsState> {
        store.save(&store.identity().scope, &store.identity().workspace_id, write(theme, expected, key)).await
    }
    async fn read(store: &SignedInStore) -> (i64, Value) {
        let state = store.get(&store.identity().scope, &store.identity().workspace_id).await
            .expect("read the settings").expect("stored settings");
        (state.generation, state.settings_state["theme"].clone())
    }

    let directory = TempDir::new().expect("tempdir");
    let (_, storage, a) = open_store(&directory).await;
    let b = SignedInStore {
        inner: a.inner.clone(),
        fixture: a.fixture.another_login().await.expect("second login beside the first"),
    };
    assert_ne!(a.identity().session_id, b.identity().session_id);
    save(&a, "dark", 0, "seed").await.expect("seed");
    // Login B gets a row of its own, so that later saves update two different rows.
    save(&b, "dark", 1, "seed").await.expect("seed of the other login");
    assert_eq!(read(&a).await, (2, json!("dark")));
    assert_eq!(read(&b).await, (2, json!("dark")));

    save(&a, "light", 2, "a").await.expect("login A saves first");
    assert!(matches!(
        save(&b, "dark", 2, "b").await,
        Err(SurrealWorkspaceSettingsError::StaleGeneration { expected: 2, actual: 3 })
    ));
    assert_eq!(read(&b).await, (3, json!("light")), "the save of login A stays");
    assert_eq!(save(&b, "dark", 3, "b-again").await.expect("after reading again").generation, 4);
    assert_eq!(read(&a).await, (4, json!("dark")));

    let (from_a, from_b) = tokio::join!(save(&a, "light", 4, "race"), save(&b, "dark", 4, "race"));
    let winner = match (&from_a, &from_b) {
        (Ok(stored), Err(SurrealWorkspaceSettingsError::StaleGeneration { expected: 4, actual: 5 }))
        | (Err(SurrealWorkspaceSettingsError::StaleGeneration { expected: 4, actual: 5 }), Ok(stored)) => {
            (stored.generation, stored.settings_state["theme"].clone())
        }
        outcomes => panic!("one save wins and the other is stale: {outcomes:?}"),
    };
    assert_eq!(winner.0, 5);
    assert_eq!(read(&a).await, winner);
    assert_eq!(read(&b).await, winner);
    let receipts = "SELECT * FROM kernel_event_ledger WHERE source_component = 'workspace_settings_state';";
    assert_eq!(owner_query(&storage, receipts).await.len(), 5, "one receipt per accepted save");
    storage.shutdown().await.expect("shutdown");
}

#[test]
fn malformed_duplicate_and_idempotency_conflict_writes_append_no_event() {
    run_on_large_stack("malformed_duplicate_and_idempotency_conflict_writes_append_no_event", Flavor::CurrentThread, malformed_duplicate_and_idempotency_conflict_writes_append_no_event_body);
}

async fn malformed_duplicate_and_idempotency_conflict_writes_append_no_event_body() {
    let directory = TempDir::new().expect("tempdir");
    let (_, storage, store) = open_store(&directory).await;
    let scope = store.identity().scope.clone();
    let workspace_id = store.identity().workspace_id.clone();
    let workspace_id = workspace_id.as_str();

    for invalid in [
        json!("not-an-object"),
        json!({"schema_id": "wrong"}),
        json!({
            "schema_id": "hsk.workspace_settings_state@1",
            "theme": "dark",
            "custom_theme_tokens": {},
            "keybindings": {
                "app.quick_switcher.open": "Ctrl-K",
                "app.command_palette.open": "Mod-k"
            },
            "settings": {"view_mode": "NSFW", "swarm_board_default_open": false}
        }),
    ] {
        assert!(matches!(
            store
                .save(
                    &scope,
                    workspace_id,
                    SurrealWorkspaceSettingsWrite {
                        settings_state: invalid,
                        expected_generation: Some(0),
                        idempotency_key: Uuid::now_v7().to_string(),
                    },
                )
                .await,
            Err(SurrealWorkspaceSettingsError::Validation(_))
        ));
    }
    assert_eq!(
        workspace_settings_test_event_count(&storage, &scope, workspace_id)
            .await
            .expect("no invalid-write events"),
        0
    );

    store
        .save(
            &scope,
            workspace_id,
            SurrealWorkspaceSettingsWrite {
                settings_state: settings("dark"),
                expected_generation: Some(0),
                idempotency_key: "same-key".to_owned(),
            },
        )
        .await
        .expect("accepted write");
    assert!(matches!(
        store
            .save(
                &scope,
                workspace_id,
                SurrealWorkspaceSettingsWrite {
                    settings_state: settings("light"),
                    expected_generation: Some(1),
                    idempotency_key: "same-key".to_owned(),
                },
            )
            .await,
        Err(SurrealWorkspaceSettingsError::IdempotencyConflict)
    ));
    assert_eq!(
        workspace_settings_test_event_count(&storage, &scope, workspace_id)
            .await
            .expect("idempotency conflict event count"),
        1
    );
    storage.shutdown().await.expect("shutdown");
}

#[test]
fn concurrent_compare_and_set_has_one_winner_and_one_stale_loser() {
    run_on_large_stack("concurrent_compare_and_set_has_one_winner_and_one_stale_loser", Flavor::CurrentThread, concurrent_compare_and_set_has_one_winner_and_one_stale_loser_body);
}

async fn concurrent_compare_and_set_has_one_winner_and_one_stale_loser_body() {
    let directory = TempDir::new().expect("tempdir");
    let (_, storage, store) = open_store(&directory).await;
    let scope = store.identity().scope.clone();
    let workspace_id = store.identity().workspace_id.clone();
    let workspace_id = workspace_id.as_str();
    store
        .save(
            &scope,
            workspace_id,
            SurrealWorkspaceSettingsWrite {
                settings_state: settings("dark"),
                expected_generation: Some(0),
                idempotency_key: "seed".to_owned(),
            },
        )
        .await
        .expect("seed");

    let (first, second) = store
        .with_update(async {
            tokio::join!(
                store.inner.save(
                    &scope,
                    workspace_id,
                    SurrealWorkspaceSettingsWrite {
                        settings_state: settings("light"),
                        expected_generation: Some(1),
                        idempotency_key: "race-a".to_owned(),
                    }
                ),
                store.inner.save(
                    &scope,
                    workspace_id,
                    SurrealWorkspaceSettingsWrite {
                        settings_state: settings("dark"),
                        expected_generation: Some(1),
                        idempotency_key: "race-b".to_owned(),
                    }
                )
            )
        })
        .await;
    let outcomes = [first, second];
    assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1, "{outcomes:?}");
    // The data comes before the loser's error, so a storage conflict still shows whether the data stayed whole.
    assert_eq!(
        workspace_settings_test_event_count(&storage, &scope, workspace_id)
            .await
            .expect("exactly seed plus race winner"),
        2,
        "{outcomes:?}"
    );
    assert_eq!(
        store
            .get(&scope, workspace_id)
            .await
            .expect("latest read")
            .expect("latest row")
            .generation,
        2,
        "{outcomes:?}"
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|result| matches!(
                result,
                Err(SurrealWorkspaceSettingsError::StaleGeneration {
                    expected: 1,
                    actual: 2
                })
            ))
            .count(),
        1,
        "{outcomes:?}"
    );
    storage.shutdown().await.expect("shutdown");
}

#[test]
fn save_without_the_signed_in_user_of_this_scope_is_refused_and_writes_nothing() {
    run_on_large_stack("save_without_the_signed_in_user_of_this_scope_is_refused_and_writes_nothing", Flavor::CurrentThread, save_without_the_signed_in_user_of_this_scope_is_refused_and_writes_nothing_body);
}

async fn save_without_the_signed_in_user_of_this_scope_is_refused_and_writes_nothing_body() {
    const ROWS: &str = "SELECT * FROM workspace_settings_authority;";
    const EVENTS: &str =
        "SELECT * FROM kernel_event_ledger WHERE source_component = 'workspace_settings_state';";
    let directory = TempDir::new().expect("tempdir");
    let (_, storage, store) = open_store(&directory).await;
    let scope = store.identity().scope.clone();
    let workspace_id = store.identity().workspace_id.clone();
    let workspace_id = workspace_id.as_str();
    let write = || SurrealWorkspaceSettingsWrite {
        settings_state: settings("dark"),
        expected_generation: Some(0),
        idempotency_key: "refused-then-accepted".to_owned(),
    };

    // Nobody is signed in: the call runs as the database owner, which could write the row.
    assert!(matches!(
        store.inner.save(&scope, workspace_id, write()).await,
        Err(SurrealWorkspaceSettingsError::IncompleteScope)
    ));

    // Somebody is signed in, but the scope names another session.
    let mut session = scope.clone();
    session.authenticated_session = Some(AuthenticatedSessionRef::from_uuid(Uuid::now_v7()));
    assert!(matches!(
        store.save(&session, workspace_id, write()).await,
        Err(SurrealWorkspaceSettingsError::IncompleteScope)
    ));

    // The right user, but in a Workspace Read operation. This session may write the settings row, so the refusal
    // comes from the receipt: the ledger admits it only for Workspace Update, and the row needs its receipt.
    let refused = store
        .fixture
        .workspace_read()
        .await
        .expect("Workspace Read operation")
        .run(async { Ok(store.inner.save(&scope, workspace_id, write()).await) })
        .await
        .expect("run as the signed-in user")
        .expect_err("a read operation must not save")
        .to_string();
    assert!(
        refused.contains("for field `event_ledger_event_id`, with record `workspace_settings_authority:")
            && refused.contains("record::exists($value)"),
        "{refused}"
    );
    assert!(owner_query(&storage, ROWS).await.is_empty());
    assert!(owner_query(&storage, EVENTS).await.is_empty());

    // The session is right, but the scope names another account, person or access space. The create rule of
    // workspace_settings_authority refuses the row, and the check at the end of the save rolls the receipt back.
    let mut owner = scope.clone();
    owner.owner_account_id = OwnerAccountId::from_uuid(Uuid::now_v7());
    let mut actor = scope.clone();
    actor.actor_principal_id = ActorPrincipalId::from_uuid(Uuid::now_v7());
    let mut access_space = scope.clone();
    access_space.access_space = Some(AccessSpaceRef::from_uuid(Uuid::now_v7()));
    for foreign in [&owner, &actor, &access_space] {
        let refused = store
            .save(foreign, workspace_id, write())
            .await
            .expect_err("a foreign scope must not save")
            .to_string();
        assert!(refused.contains("workspace-settings exact-scope mutation verification failed"), "{refused}");
    }
    assert!(owner_query(&storage, ROWS).await.is_empty());
    assert!(owner_query(&storage, EVENTS).await.is_empty());

    // The same write by the signed-in user of this scope is accepted, so only the user made the difference.
    let stored = store
        .save(&scope, workspace_id, write())
        .await
        .expect("save as the signed-in user");
    assert_eq!(stored.generation, 1);
    assert_eq!(owner_query(&storage, ROWS).await.len(), 1);
    assert_eq!(owner_query(&storage, EVENTS).await.len(), 1);
    storage.shutdown().await.expect("shutdown");
}

#[test]
fn legacy_unattributed_row_is_never_visible_or_mutated() {
    run_on_large_stack("legacy_unattributed_row_is_never_visible_or_mutated", Flavor::CurrentThread, legacy_unattributed_row_is_never_visible_or_mutated_body);
}

async fn legacy_unattributed_row_is_never_visible_or_mutated_body() {
    let directory = TempDir::new().expect("tempdir");
    let (_, storage, store) = open_store(&directory).await;
    let scope = store.identity().scope.clone();
    let workspace_id = store.identity().workspace_id.clone();
    let workspace_id = workspace_id.as_str();
    // The product cannot write a row without attribution. The owner puts the table back to the state before
    // the strict schema, seeds the row for the real workspace and applies the product's own schema over it.
    owner_query(
        &storage,
        "REMOVE TABLE workspace_settings_authority; \
         DEFINE TABLE workspace_settings_authority SCHEMALESS PERMISSIONS NONE;",
    )
    .await;
    workspace_settings_test_seed_legacy_unscoped_row(&storage, workspace_id, settings("dark"))
        .await
        .expect("seed legacy row before schema hardening");
    const LEGACY: &str = "SELECT * FROM workspace_settings_authority:legacy;";
    let legacy = owner_query(&storage, LEGACY).await;
    assert_eq!(legacy.len(), 1);
    owner_query(
        &storage,
        include_str!("../src/storage/surreal/workspace_settings_schema.surql"),
    )
    .await;
    // Refuses every catalog that is not exactly the production catalog.
    bootstrap_workspace_settings_schema(&storage)
        .await
        .expect("bootstrap strict schema over legacy data");
    assert!(store
        .inner
        .get(&scope, workspace_id)
        .await
        .expect("legacy row must not make the exact owner query fail")
        .is_none());
    assert!(store
        .get(&scope, workspace_id)
        .await
        .expect("legacy row must not make the exact query fail")
        .is_none());
    let stored = store
        .save(
            &scope,
            workspace_id,
            SurrealWorkspaceSettingsWrite {
                settings_state: settings("light"),
                expected_generation: Some(0),
                idempotency_key: "scoped-first-write".to_owned(),
            },
        )
        .await
        .expect("scoped authority is created separately");
    assert_eq!(stored.generation, 1);
    assert_eq!(stored.settings_state["theme"], "light");
    assert_eq!(
        workspace_settings_test_event_count(&storage, &scope, workspace_id)
            .await
            .expect("only scoped event is visible"),
        1
    );
    assert_eq!(owner_query(&storage, LEGACY).await, legacy);
    storage.shutdown().await.expect("shutdown");
}
