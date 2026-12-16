include!("limits.rs");
include!("dispatch.rs");
include!("events.rs");
include!("resume.rs");

#[cfg(test)]
#[path = "native_projection_tests.rs"]
mod native_projection_tests;

include!("run_contract_tests.rs");
