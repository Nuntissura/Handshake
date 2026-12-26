#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub occurrence: String,
    pub note: String,
    pub kind: String,
    pub block: String,
}

#[derive(Clone)]
pub enum Status {
    Idle,
    Loading,
    Ready { text: String, source_version: u64 },
    Missing,
    Denied,
    Failed,
}
