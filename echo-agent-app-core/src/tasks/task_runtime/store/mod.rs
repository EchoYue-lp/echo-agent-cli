pub(crate) mod queries;
use super::settlement_evidence::{
    LateSuccessEvidence, SuccessEvidenceSettlement, classify_run_completion,
};
use queries::RunHeaderQuery;

include!("journal.rs");
include!("workspace.rs");
include!("runtime.rs");
include!("projection.rs");
include!("tests.rs");

#[cfg(test)]
mod sqlite_authority_process_tests;
