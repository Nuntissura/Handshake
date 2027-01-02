//! One database as the backend has it (SurrealDB with RocksDB on disk), people who sign in, and two other processes.

use std::process::{Child, Command};
use std::sync::Arc;

use handshake_gpu_quota::{
    configure, read, register, ClaimRequest, Ledger, Limits, Outcome, Process, QuotaError, SCHEMA,
};
use handshake_gpu_start_allowance::{StartAllowance, ALLOWANCE_BYTES, PART_BYTES};
use surrealdb::engine::local::{Db, RocksDb};
use surrealdb::opt::auth::Record;
use surrealdb::types::SurrealValue;
use surrealdb::Surreal;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

const GIB: u64 = 1 << 30;
const DEVICE: &str = "10de-2684-0011";

/// The host's side in small: accounts that sign in, and its answer to who has which right.
const HOST: &str = "
DEFINE TABLE person SCHEMAFULL PERMISSIONS FOR select WHERE id = $auth.id;
DEFINE FIELD rights ON TABLE person TYPE array<string>;
DEFINE ACCESS person ON DATABASE TYPE RECORD SIGNIN (SELECT * FROM type::record('person', $name));
CREATE person:owner SET rights = ['register', 'read', 'configure'];
CREATE person:member SET rights = [];
DEFINE FUNCTION OVERWRITE fn::gpu_quota_right($policy: string, $action: string) {
    RETURN $access = 'person' AND $auth.rights CONTAINS $action;
};";

#[derive(SurrealValue)]
struct Name {
    name: String,
}

async fn person(system: &Surreal<Db>, name: &str) -> Surreal<Db> {
    let session = system.clone();
    session.use_ns("checks").use_db("checks").await.unwrap();
    session
        .signin(Record {
            namespace: "checks".into(),
            database: "checks".into(),
            access: "person".into(),
            params: Name { name: name.into() },
        })
        .await
        .unwrap();
    session
}

fn request(process: Process, account: Option<&str>, gib: u64) -> ClaimRequest {
    ClaimRequest {
        operation: Uuid::now_v7(),
        module: if account.is_some() { "studio" } else { "shell" }.into(),
        client: 1,
        for_shell: account.is_none(),
        account: account.map(Into::into),
        provenance: [7; 32],
        device: DEVICE.into(),
        device_generation: 1,
        process,
        shared: false,
        bytes: gib * GIB,
        device_free_bytes: None,
    }
}

struct Killed(Child);

impl Killed {
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Killed {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Two processes at work, in the order in which they answered: the process, its start allowance, its connection.
async fn two_holders(installation: &str) -> Vec<(Killed, Process, u64, BufReader<TcpStream>)> {
    let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = door.local_addr().unwrap().to_string();
    let mut children: Vec<Killed> = (0..2)
        .map(|_| {
            let holder = Command::new(env!("CARGO_BIN_EXE_holder")).args([&address, installation]).spawn();
            Killed(holder.unwrap())
        })
        .collect();
    let mut holders = Vec::new();
    while !children.is_empty() {
        let mut line = String::new();
        let mut stream = BufReader::new(door.accept().await.unwrap().0);
        stream.read_line(&mut line).await.unwrap();
        let said: Vec<u64> = line.split_whitespace().map(|number| number.parse().unwrap()).collect();
        let process = Process { id: said[0] as u32, birth_100ns: said[1] };
        let child = children.iter().position(|child| child.0.id() == process.id).unwrap();
        holders.push((children.remove(child), process, said[2], stream));
    }
    holders
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_limit_and_its_ledger() {
    let folder = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(Uuid::now_v7().to_string());
    let system = Surreal::new::<RocksDb>(folder).await.unwrap();
    system.use_ns("checks").use_db("checks").await.unwrap();
    system.query(SCHEMA).await.unwrap().check().unwrap();
    let policy = Uuid::now_v7();
    let limits = Limits::proposed(8 * GIB, true).unwrap();
    assert_eq!(limits.limit_bytes, 6 * GIB);
    let denied = Err(QuotaError::HostQuotaUnavailable);

    // No policy: nothing is opened. Before the host says who has the right, nobody has it.
    let nothing = Ledger::open(system.clone(), "checks", "checks", policy).await.map(|_| ());
    assert_eq!(nothing, denied);
    system.query(HOST).await.unwrap().check().unwrap();

    // Without the right: no registration, no reading, no change, and no claim is seen.
    let (owner, member) = (person(&system, "owner").await, person(&system, "member").await);
    assert_eq!(register(&member, policy, "here", DEVICE, limits).await, denied);
    register(&owner, policy, "here", DEVICE, limits).await.unwrap();
    assert_eq!(read(&member, policy).await.map(|_| ()), denied);
    assert_eq!(configure(&member, policy, 1, limits).await.map(|_| ()), denied);

    let ledger = Arc::new(Ledger::open(system.clone(), "checks", "checks", policy).await.unwrap());
    let mut holders = two_holders(&policy.to_string()).await;
    let (first, second) = (holders[0].1, holders[1].1);

    // Two processes ask at once, 12 times, for 1 GiB of the 5 GiB that are not the window's: exactly 5 get it.
    let asked: Vec<_> = (0..12)
        .map(|number| {
            let ledger = ledger.clone();
            let (process, account) = if number % 2 == 0 { (first, "a") } else { (second, "b") };
            tokio::spawn(async move { (process, ledger.admit(request(process, Some(account), 1)).await) })
        })
        .collect();
    let mut admitted = Vec::new();
    for task in asked {
        match task.await.unwrap() {
            (process, Ok(claim)) => admitted.push((process, claim)),
            (_, Err(QuotaError::NotEnough { missing_bytes, holders, others_bytes })) => {
                assert_eq!(missing_bytes, GIB);
                // Of its own account the module is named, of the other one only the sum.
                assert_eq!(holders.iter().map(|holder| holder.bytes).sum::<u64>() + others_bytes, 5 * GIB);
                assert!(holders.iter().all(|holder| holder.module == "studio"));
            }
            (_, Err(other)) => panic!("{other}"),
        }
    }
    assert_eq!(admitted.len(), 5);
    // The window still has its own 1 GiB, and not more.
    ledger.admit(request(first, None, 1)).await.unwrap();
    assert!(matches!(ledger.admit(request(first, None, 1)).await, Err(QuotaError::NotEnough { .. })));

    // One settlement for each claim, by its own operation; an unknown end keeps everything back.
    let (_, claim) = admitted[0];
    let used = ledger.in_use(claim.claim, claim.operation, GIB / 2).await;
    assert_eq!(used, Ok(()));
    let settle = |operation, outcome, held| ledger.settle(claim.claim, operation, outcome, held);
    assert_eq!(settle(Uuid::now_v7(), Outcome::Completed, Some(0)).await, Err(QuotaError::NotYours));
    assert_eq!(settle(claim.operation, Outcome::Unknown, Some(0)).await, Ok(0));
    let view = read(&owner, policy).await.unwrap();
    assert_eq!((view.claims, view.reserved_bytes, view.in_use_bytes, view.kept_back_bytes), (6, 5 * GIB, 0, GIB));
    assert_eq!(settle(claim.operation, Outcome::Completed, Some(0)).await, Ok(GIB));
    assert_eq!(settle(claim.operation, Outcome::Completed, Some(0)).await, Err(QuotaError::Settled));

    // No person reads a claim, the owner included, and the accounting login cannot change the limit.
    for session in [&owner, &member] {
        let seen: Vec<surrealdb::types::RecordId> =
            session.query("SELECT VALUE id FROM gpu_quota_claim;").await.unwrap().take(0).unwrap();
        assert!(seen.is_empty());
    }

    // A change on an old revision is refused; a lower limit takes nothing away and admits nothing.
    let lower = Limits { limit_bytes: 2 * GIB, ..limits };
    assert_eq!(configure(&owner, policy, 1, lower).await, Ok(2));
    assert_eq!(configure(&owner, policy, 1, limits).await, Err(QuotaError::Changed { revision: 2 }));
    assert!(matches!(ledger.admit(request(first, Some("a"), 1)).await, Err(QuotaError::NotEnough { .. })));
    assert_eq!(read(&owner, policy).await.unwrap().claims, 5);

    // The start allowance: both processes together had 1 GiB at most, and this one gets nothing.
    assert_eq!(holders[0].2 + holders[1].2, ALLOWANCE_BYTES);
    let mut start = StartAllowance::of(&policy.to_string());
    assert_eq!(start.take(PART_BYTES), 0);

    // Kill the second process. Only its memory comes back, in both places, and its number is refused from then on.
    let held: u64 = admitted[1..].iter().filter(|(process, _)| *process == second).map(|(_, claim)| claim.bytes).sum();
    assert_eq!(ledger.settle_ended_processes().await, Ok(0));
    holders[1].0.kill();
    assert_eq!(ledger.settle_ended_processes().await, Ok(held));
    assert_eq!(ledger.settle_ended_processes().await, Ok(0));
    assert_eq!(start.take(ALLOWANCE_BYTES), holders[1].2);
    assert_eq!(ledger.admit(request(second, Some("b"), 1)).await, Err(QuotaError::UnknownProcess));
    // The same number with another start time is another process.
    let other = Process { birth_100ns: first.birth_100ns + 1, ..first };
    assert_eq!(ledger.admit(request(other, Some("a"), 1)).await, Err(QuotaError::UnknownProcess));

    // What the window took before the limit was read is counted over the limit, up to 1 GiB.
    ledger.enter_start(request(first, None, 1)).await.unwrap();
    assert_eq!(ledger.enter_start(request(first, None, 1)).await.map(|_| ()), denied);
    assert_eq!(ledger.enter_start(request(first, Some("a"), 1)).await.map(|_| ()), denied);

    // Without a valid right of its own the ledger admits nothing.
    ledger.revoke().await.unwrap();
    assert_eq!(ledger.admit(request(first, None, 1)).await.map(|_| ()), denied);
}
