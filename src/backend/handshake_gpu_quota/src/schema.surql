-- The graphics memory limit and its ledger (MT-278, GPU-QUOTA-001 to 018).
--
-- Two kinds of login reach these rows, each through the rules on the rows:
--   * a person, when fn::gpu_quota_right says yes for that exact policy and action;
--   * the accounting login `gpu_quota_accounting`, which reads the policy and keeps the ledger of its one policy.
-- A system login is used only to define this schema and to issue the accounting login.

-- Who may 'register', 'read' or 'configure' a policy. The accounts of the host decide: the host replaces this function.
-- As long as it does not, nobody may.
DEFINE FUNCTION IF NOT EXISTS fn::gpu_quota_right($policy: string, $action: string) { RETURN false; };

DEFINE FUNCTION OVERWRITE fn::gpu_quota_person($policy: string, $action: string) {
    IF $access = 'gpu_quota_accounting' { RETURN false; };
    RETURN fn::gpu_quota_right($policy, $action);
};

DEFINE TABLE OVERWRITE gpu_quota_service SCHEMAFULL PERMISSIONS FOR select WHERE id = $auth.id FOR create, update, delete NONE;
DEFINE FIELD OVERWRITE policy ON TABLE gpu_quota_service TYPE record<gpu_quota_policy>;
DEFINE FIELD OVERWRITE verifier ON TABLE gpu_quota_service TYPE string PERMISSIONS NONE;
DEFINE FIELD OVERWRITE not_after ON TABLE gpu_quota_service TYPE datetime;
DEFINE FIELD OVERWRITE revoked_at ON TABLE gpu_quota_service TYPE option<datetime>;

DEFINE ACCESS OVERWRITE gpu_quota_accounting ON DATABASE TYPE RECORD
    SIGNIN (SELECT * FROM type::record('gpu_quota_service', $service)
        WHERE verifier = crypto::sha256($secret) AND revoked_at = NONE AND not_after > time::now())
    DURATION FOR TOKEN 5m, FOR SESSION 12h;

DEFINE FUNCTION OVERWRITE fn::gpu_quota_accounts($policy: record<gpu_quota_policy>) {
    RETURN $access = 'gpu_quota_accounting' AND $auth.policy = $policy
        AND $auth.revoked_at = NONE AND $auth.not_after > time::now();
};

DEFINE TABLE OVERWRITE gpu_quota_policy SCHEMAFULL PERMISSIONS
    FOR select WHERE fn::gpu_quota_accounts(id) OR fn::gpu_quota_person(record::id(id), 'read')
    FOR create WHERE fn::gpu_quota_person(record::id(id), 'register')
    FOR update WHERE fn::gpu_quota_person(record::id(id), 'configure')
    FOR delete NONE;
DEFINE FIELD OVERWRITE installation ON TABLE gpu_quota_policy TYPE string READONLY ASSERT string::len($value) IN 1..=128;
DEFINE FIELD OVERWRITE device ON TABLE gpu_quota_policy TYPE string READONLY ASSERT string::len($value) IN 1..=128;
DEFINE FIELD OVERWRITE revision ON TABLE gpu_quota_policy TYPE int ASSERT $value = ($before ?? 0) + 1;
DEFINE FIELD OVERWRITE limit_bytes ON TABLE gpu_quota_policy TYPE int ASSERT $value >= 1073741824 AND $value <= 1125899906842624;
DEFINE FIELD OVERWRITE max_claims ON TABLE gpu_quota_policy TYPE int ASSERT $value >= 1 AND $value <= 4096;
DEFINE FIELD OVERWRITE max_in_flight ON TABLE gpu_quota_policy TYPE int ASSERT $value >= 1 AND $value <= 1024;
DEFINE FIELD OVERWRITE state ON TABLE gpu_quota_policy TYPE 'active' | 'retired';
DEFINE FIELD OVERWRITE changed_at ON TABLE gpu_quota_policy TYPE datetime VALUE time::now();
DEFINE FIELD OVERWRITE changed_by ON TABLE gpu_quota_policy TYPE string VALUE <string>$auth.id;
DEFINE INDEX OVERWRITE gpu_quota_policy_domain ON TABLE gpu_quota_policy FIELDS installation, device UNIQUE;

-- The totals of one policy. Every change of a claim writes this row, so two changes at once conflict and one runs again.
DEFINE TABLE OVERWRITE gpu_quota_ledger SCHEMAFULL PERMISSIONS
    FOR select WHERE fn::gpu_quota_accounts(policy) OR fn::gpu_quota_person(record::id(policy), 'read')
    FOR create, update WHERE fn::gpu_quota_accounts(policy)
    FOR delete NONE;
DEFINE FIELD OVERWRITE policy ON TABLE gpu_quota_ledger TYPE record<gpu_quota_policy>;
DEFINE FIELD OVERWRITE change ON TABLE gpu_quota_ledger TYPE int;
DEFINE FIELD OVERWRITE claims ON TABLE gpu_quota_ledger TYPE int;
DEFINE FIELD OVERWRITE reserved_bytes ON TABLE gpu_quota_ledger TYPE int;
DEFINE FIELD OVERWRITE in_use_bytes ON TABLE gpu_quota_ledger TYPE int;
DEFINE FIELD OVERWRITE kept_back_bytes ON TABLE gpu_quota_ledger TYPE int;

-- One claim. No content, prompts, file names or paths. Only the accounting login reads it: no person sees a claim.
DEFINE TABLE OVERWRITE gpu_quota_claim SCHEMAFULL PERMISSIONS
    FOR select, create, update WHERE fn::gpu_quota_accounts(policy)
    FOR delete NONE;
DEFINE FIELD OVERWRITE policy ON TABLE gpu_quota_claim TYPE record<gpu_quota_policy> READONLY;
-- 0: admitted under the start allowance, before a policy could be read (GPU-QUOTA-017).
DEFINE FIELD OVERWRITE policy_revision ON TABLE gpu_quota_claim TYPE int READONLY ASSERT $value >= 0;
DEFINE FIELD OVERWRITE operation ON TABLE gpu_quota_claim TYPE string READONLY ASSERT $value = /^[0-9a-f-]{36}$/;
DEFINE FIELD OVERWRITE module ON TABLE gpu_quota_claim TYPE string READONLY ASSERT $value = /^[a-z0-9_.-]{1,64}$/;
DEFINE FIELD OVERWRITE client ON TABLE gpu_quota_claim TYPE int READONLY;
DEFINE FIELD OVERWRITE for_shell ON TABLE gpu_quota_claim TYPE bool READONLY;
DEFINE FIELD OVERWRITE account ON TABLE gpu_quota_claim TYPE option<string> READONLY ASSERT $value = NONE OR string::len($value) IN 1..=128;
DEFINE FIELD OVERWRITE provenance ON TABLE gpu_quota_claim TYPE string READONLY ASSERT $value = /^[0-9a-f]{64}$/;
DEFINE FIELD OVERWRITE device ON TABLE gpu_quota_claim TYPE string READONLY;
DEFINE FIELD OVERWRITE device_generation ON TABLE gpu_quota_claim TYPE int READONLY;
DEFINE FIELD OVERWRITE process_id ON TABLE gpu_quota_claim TYPE int READONLY;
DEFINE FIELD OVERWRITE process_birth ON TABLE gpu_quota_claim TYPE int READONLY;
-- Memory another process may hold too: the end of this process does not settle it (GPU-QUOTA-018).
DEFINE FIELD OVERWRITE shared ON TABLE gpu_quota_claim TYPE bool READONLY;
DEFINE FIELD OVERWRITE charged_bytes ON TABLE gpu_quota_claim TYPE int ASSERT $value >= 0 AND ($before = NONE OR $value <= $before);
DEFINE FIELD OVERWRITE in_use_bytes ON TABLE gpu_quota_claim TYPE int ASSERT $value >= 0 AND $value <= $this.charged_bytes;
DEFINE FIELD OVERWRITE state ON TABLE gpu_quota_claim TYPE 'open' | 'kept_back' | 'settled'
    ASSERT $before != 'settled' AND ($value != 'open' OR $before = NONE OR $before = 'open');
DEFINE FIELD OVERWRITE outcome ON TABLE gpu_quota_claim TYPE option<string>;
DEFINE FIELD OVERWRITE opened_at ON TABLE gpu_quota_claim TYPE datetime DEFAULT time::now() READONLY;
DEFINE FIELD OVERWRITE settled_at ON TABLE gpu_quota_claim TYPE option<datetime>;
DEFINE INDEX OVERWRITE gpu_quota_claim_operation ON TABLE gpu_quota_claim FIELDS policy, operation UNIQUE;
DEFINE INDEX OVERWRITE gpu_quota_claim_state ON TABLE gpu_quota_claim FIELDS policy, state;

-- Each function below is one statement of its caller, and so one transaction. A refusal is returned before any write.

DEFINE FUNCTION OVERWRITE fn::gpu_quota_charged($policy: record<gpu_quota_policy>) {
    RETURN SELECT module, account, for_shell, policy_revision, state, charged_bytes, in_use_bytes
        FROM gpu_quota_claim WHERE policy = $policy AND state IN ['open', 'kept_back'];
};

DEFINE FUNCTION OVERWRITE fn::gpu_quota_balance($policy: record<gpu_quota_policy>) {
    LET $held = fn::gpu_quota_charged($policy);
    LET $open = $held[WHERE state = 'open'];
    LET $in_use = math::sum($open.in_use_bytes);
    LET $row = type::record('gpu_quota_ledger', record::id($policy));
    LET $last = (SELECT VALUE change FROM $row)[0] ?? 0;
    UPSERT $row CONTENT {
        policy: $policy, change: $last + 1, claims: array::len($held), in_use_bytes: $in_use,
        reserved_bytes: math::sum($open.charged_bytes) - $in_use,
        kept_back_bytes: math::sum($held[WHERE state = 'kept_back'].charged_bytes)
    };
};

DEFINE FUNCTION OVERWRITE fn::gpu_quota_open($id: string, $revision: int, $claim: object) {
    CREATE type::record('gpu_quota_claim', $id) CONTENT object::extend($claim, {
        policy_revision: $revision, in_use_bytes: 0, state: 'open'
    });
    fn::gpu_quota_balance($claim.policy);
};

-- 1 GiB of the limit is the window's: other work never takes the part of it that the window does not use.
DEFINE FUNCTION OVERWRITE fn::gpu_quota_admit($id: string, $claim: object) {
    LET $policy = (SELECT * FROM $claim.policy)[0];
    IF $policy = NONE OR $policy.state != 'active' OR $policy.device != $claim.device { RETURN { answer: 'unavailable' }; };
    LET $held = fn::gpu_quota_charged($claim.policy);
    IF array::len($held) >= $policy.max_claims { RETURN { answer: 'claims' }; };
    LET $asked = $claim.charged_bytes;
    LET $shell = math::sum($held[WHERE for_shell = true].charged_bytes);
    LET $work = math::sum($held[WHERE for_shell = false].charged_bytes);
    LET $window = IF $claim.for_shell { $shell + $asked } ELSE { $shell };
    LET $others = IF $claim.for_shell { $work } ELSE { $work + $asked };
    LET $missing = $others + math::max([$window, 1073741824]) - $policy.limit_bytes;
    IF $missing > 0 {
        -- Names only the window and the modules of the same account; the rest is one number.
        LET $seen = $held[WHERE for_shell = true OR (account != NONE AND account = $claim.account)];
        RETURN {
            answer: 'memory', missing: $missing,
            holders: (SELECT module, math::sum(charged_bytes) AS bytes FROM $seen GROUP BY module),
            others: $shell + $work - math::sum($seen.charged_bytes)
        };
    };
    fn::gpu_quota_open($id, $policy.revision, $claim);
    RETURN { answer: 'admitted', revision: $policy.revision, max_in_flight: $policy.max_in_flight };
};

-- Enter what the window took before a policy could be read. It is counted whatever the limit is by now; together these
-- claims never pass 1 GiB.
DEFINE FUNCTION OVERWRITE fn::gpu_quota_enter_start($id: string, $claim: object) {
    LET $policy = (SELECT * FROM $claim.policy)[0];
    IF $policy = NONE OR $policy.state != 'active' OR $policy.device != $claim.device { RETURN { answer: 'unavailable' }; };
    LET $start = math::sum(fn::gpu_quota_charged($claim.policy)[WHERE policy_revision = 0].charged_bytes);
    IF !$claim.for_shell OR $start + $claim.charged_bytes > 1073741824 { RETURN { answer: 'unavailable' }; };
    fn::gpu_quota_open($id, 0, $claim);
    RETURN { answer: 'admitted', revision: 0, max_in_flight: $policy.max_in_flight };
};

-- The next state of one claim, asked for by its own operation. $keep: what it goes on holding; NONE when that is unknown.
DEFINE FUNCTION OVERWRITE fn::gpu_quota_settle($policy: record<gpu_quota_policy>, $id: string, $operation: string, $outcome: string, $keep: option<int>) {
    LET $claim = (SELECT * FROM type::record('gpu_quota_claim', $id) WHERE policy = $policy AND operation = $operation)[0];
    IF $claim = NONE { RETURN { answer: 'not_yours' }; };
    IF $claim.state = 'settled' { RETURN { answer: 'settled' }; };
    LET $left = $keep ?? $claim.charged_bytes;
    IF $left > $claim.charged_bytes { RETURN { answer: 'over' }; };
    LET $ended = $left = 0;
    UPDATE $claim.id SET outcome = $outcome, charged_bytes = $left, in_use_bytes = 0,
        state = IF $ended { 'settled' } ELSE { 'kept_back' }, settled_at = IF $ended { time::now() } ELSE { NONE };
    fn::gpu_quota_balance($policy);
    RETURN { answer: 'ok', released: $claim.charged_bytes - $left };
};

DEFINE FUNCTION OVERWRITE fn::gpu_quota_in_use($policy: record<gpu_quota_policy>, $id: string, $operation: string, $bytes: int) {
    LET $claim = (SELECT * FROM type::record('gpu_quota_claim', $id) WHERE policy = $policy AND operation = $operation)[0];
    IF $claim = NONE { RETURN { answer: 'not_yours' }; };
    IF $claim.state != 'open' { RETURN { answer: 'settled' }; };
    IF $bytes > $claim.charged_bytes { RETURN { answer: 'over' }; };
    UPDATE $claim.id SET in_use_bytes = $bytes;
    fn::gpu_quota_balance($policy);
    RETURN { answer: 'ok', released: 0 };
};

-- The system has proven the end of exactly this process (GPU-QUOTA-018).
DEFINE FUNCTION OVERWRITE fn::gpu_quota_process_ended($policy: record<gpu_quota_policy>, $process: int, $birth: int) {
    LET $claims = SELECT * FROM gpu_quota_claim WHERE policy = $policy AND state IN ['open', 'kept_back']
        AND process_id = $process AND process_birth = $birth AND shared = false;
    IF array::len($claims) = 0 { RETURN { answer: 'ok', released: 0 }; };
    UPDATE $claims.id SET outcome = 'process_ended', charged_bytes = 0, in_use_bytes = 0, state = 'settled', settled_at = time::now();
    fn::gpu_quota_balance($policy);
    RETURN { answer: 'ok', released: math::sum($claims.charged_bytes) };
};
