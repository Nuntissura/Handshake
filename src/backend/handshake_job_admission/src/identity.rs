use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProducerJobIdentity {
    job_id: Uuid,
    initial_trace_id: Uuid,
    reserved_workflow_run_id: Option<Uuid>,
}

impl ProducerJobIdentity {
    pub fn allocate(reserve_workflow_run: bool) -> Self {
        Self {
            job_id: Uuid::now_v7(),
            initial_trace_id: Uuid::now_v7(),
            reserved_workflow_run_id: reserve_workflow_run.then(Uuid::now_v7),
        }
    }

    pub fn job_id(&self) -> Uuid {
        self.job_id
    }

    pub fn initial_trace_id(&self) -> Uuid {
        self.initial_trace_id
    }

    pub fn reserved_workflow_run_id(&self) -> Option<Uuid> {
        self.reserved_workflow_run_id
    }

    pub(crate) fn from_parts(
        job_id: Uuid,
        initial_trace_id: Uuid,
        reserved_workflow_run_id: Option<Uuid>,
    ) -> Option<Self> {
        if !is_uuid_v7(job_id)
            || !is_uuid_v7(initial_trace_id)
            || reserved_workflow_run_id.is_some_and(|id| !is_uuid_v7(id))
        {
            return None;
        }
        Some(Self {
            job_id,
            initial_trace_id,
            reserved_workflow_run_id,
        })
    }
}

fn is_uuid_v7(id: Uuid) -> bool {
    id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122
}
