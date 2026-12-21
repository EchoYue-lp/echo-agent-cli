include!("event.rs");
include!("journal.rs");
include!("projection.rs");
include!("usage.rs");
include!("presentation.rs");
include!("chat_event_store.rs");
include!("retention.rs");
mod hitl_current;
pub use hitl_current::{
    HitlRequestAdmission, HitlRequestPage, HitlRequestReceipt, HitlRequestSnapshot,
    HitlRequestStatus, HitlScopePage,
};
mod session;
pub(crate) use session::ChatJournalCompletion;
use session::is_batchable_stream_event;
#[cfg(feature = "test-utils")]
mod stream_write_metrics;
pub use session::{
    ChatJournalBatchObserver, ChatJournalSession, bind_owned_run_chat_session,
    bind_owned_run_chat_session_with_observer,
};
#[cfg(feature = "test-utils")]
pub use stream_write_metrics::{ChatStreamWriteMetrics, ChatStreamWriteObservation};
mod native_anchor_refs;
mod native_display_activity;
mod native_source_refs;
pub(crate) use native_display_activity::validate_snapshot_activity_bodies;
pub use native_display_activity::{
    NativeDisplayActivityBodyRef, NativeDisplayActivityHeader, NativeDisplayActivityImportBundle,
    NativeDisplayActivityImportReceipt, NativeDisplayActivityItem, NativeDisplayActivityPage,
    NativeDisplayActivityRequest, approve_native_history_activity_page,
    approve_native_history_execution_activity_page, build_native_display_activity_import_locator,
    build_native_display_activity_import_receipt, presentation_from_native_activity_import_bundle,
    read_native_activity_import_bundle_full, read_native_history_activity_body,
    read_subagent_history_page, verify_native_display_activity_import_receipt,
};
mod native_display;
pub(crate) use native_display::persisted_final_answer;
pub use native_display::{
    NativeDisplayApprovedPart, NativeDisplayApprovedToolCall, NativeDisplayImportReceipt,
    NativeDisplayPageApproval, NativeDisplayToolCallApproval, NativeDisplayToolSourceKind,
    approve_dialogue_message, approve_native_history_display_page,
    approve_native_history_tool_call_page, build_native_display_import_receipt,
};
mod native_manifest;
pub use native_manifest::{
    NativeApprovedPartPage, NativeApprovedPartRequest, NativeApprovedPartSelection,
    NativeHistoryImportHeader, NativeHistoryManifestScope, NativeHistoryManifestSelection,
    NativeHistoryManifestSelector, NativePresentationImportHeader, NativeProvenanceField,
    read_native_history_approved_part_selectors, read_native_history_manifest_selectors,
};
#[cfg(any(feature = "channels", test))]
include!("channel_reader.rs");
#[cfg(any(feature = "channels", test))]
include!("channel_delivery.rs");
#[cfg(any(test, feature = "test-utils"))]
#[path = "chat_event_store_tests.rs"]
mod chat_event_store_tests;
#[cfg(any(test, feature = "test-utils"))]
#[path = "presentation_tests.rs"]
mod presentation_tests;
#[cfg(any(test, feature = "test-utils"))]
#[path = "usage_tests.rs"]
mod usage_tests;
include!("tests.rs");

#[cfg(feature = "test-utils")]
pub(crate) use presentation_tests::native_presentation_retention_case as run_native_presentation_retention_case;
#[cfg(feature = "test-utils")]
pub(crate) use usage_tests::native_usage_retention_case as run_native_usage_retention_case;

#[cfg(test)]
mod native_display_tests;
