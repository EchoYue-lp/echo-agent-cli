//! The controlled transport observes actual model requests from the spawned
//! producer. No test installs a turn registry or a host execution scope.
use super::*;
use crate::chat_event_log::{ChatEventReplay, HitlRequestStatus};
use crate::hitl::{
    ChannelHumanLoopProvider, ChannelHumanLoopResolution, HitlRequestKind, HitlRequestOutcome,
    HitlRequestScope,
};
use crate::tasks::task_runtime::{RunTurnStatus, RuntimeEventKind};
use crate::tool_execution::{ToolExecutionOwner, ToolExecutionRepository, ToolExecutionStatus};
use echo_agent::runtime::{TurnOutcome, TurnReceipt};
use futures::FutureExt;
use std::time::Duration;
use tokio::sync::Barrier;

const CONVERSATION: &str = "scope-conversation";
const TURN: &str = "same-original-root-turn";

#[derive(Clone, Copy)]
enum ProbeMode {
    Todo,
    HumanInput,
}

struct RequestProbe {
    mode: ProbeMode,
    first_request: Option<Arc<Barrier>>,
    requests: Mutex<Vec<ChatRequest>>,
}

impl RequestProbe {
    fn new(mode: ProbeMode, first_request: Option<Arc<Barrier>>) -> Arc<Self> {
        Arc::new(Self {
            mode,
            first_request,
            requests: Mutex::new(Vec::new()),
        })
    }

    fn captured(&self) -> Vec<ChatRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl LlmClient for RequestProbe {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        nonstream(request)
    }

    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        let ordinal = {
            let mut requests = self
                .requests
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let ordinal = requests.len();
            requests.push(request.clone());
            ordinal
        };
        let gate = self.first_request.clone();
        let mode = self.mode;
        Box::pin(async move {
            if ordinal == 0
                && let Some(gate) = gate
            {
                gate.wait().await;
            }
            match (mode, ordinal) {
                (ProbeMode::Todo, 0) => scripted_call("todo_list", json!({}), request).await,
                (ProbeMode::HumanInput, 0) => {
                    scripted_call(
                        "tool_search",
                        json!({"query":"human_in_loop", "limit":1}),
                        request,
                    )
                    .await
                }
                (ProbeMode::HumanInput, 1) => {
                    scripted_call(
                        "human_in_loop",
                        json!({"reasoning":"one original Root input", "approval_type":"LLM"}),
                        request,
                    )
                    .await
                }
                _ => scripted_answer("Original Root work is complete.", request).await,
            }
        })
    }

    fn model_name(&self) -> &str {
        "actual-root-request-scope-probe"
    }
}

async fn prepare_root(
    fixture: &Fixture,
    rule: &str,
    probe: Arc<RequestProbe>,
) -> anyhow::Result<()> {
    // Bound discovery to this real, private target. The first project read is
    // still performed by the ordinary driver and its captured file provider.
    crate::tasks::task_runtime::worktree::run_git(fixture.root.path(), &["init", "-b", "main"])?;
    std::fs::write(fixture.root.path().join("Cargo.toml"), "[workspace]\n")?;
    std::fs::write(fixture.root.path().join("AGENTS.md"), rule)?;
    fixture
        .agent
        .write(move |agent| agent.set_llm_client(probe))
        .await;
    Ok(())
}

fn assert_actual_requests(
    probe: &RequestProbe,
    own_rule: &str,
    foreign_rule: &str,
    expected: usize,
) -> anyhow::Result<Vec<ChatRequest>> {
    let requests = probe.captured();
    assert_eq!(
        requests.len(),
        expected,
        "only original model requests may execute"
    );
    for request in &requests {
        let input = request
            .messages
            .iter()
            .filter_map(|message| message.content.as_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            input.contains(own_rule),
            "actual producer lost its captured project: {input}"
        );
        assert!(
            !input.contains(foreign_rule),
            "actual producer crossed the other Root owner: {input}"
        );
        assert!(
            input.contains("[eko_turn_contract]"),
            "actual model request lost its Turn contract: {input}"
        );
        assert!(input.contains("Turn origin: user"));
        assert!(input.contains("Instruction author: user"));
    }
    Ok(requests)
}

fn assert_original_root_settled(
    fixture: &Fixture,
    receipt: &TurnReceipt,
) -> anyhow::Result<String> {
    assert_eq!(receipt.turn_id.as_str(), TURN);
    assert_eq!(receipt.outcome, TurnOutcome::Completed);
    let runs = fixture.store.list_runs_for_conversation(CONVERSATION)?;
    assert_eq!(
        runs.len(),
        1,
        "the original lightweight Run is the only root authority"
    );
    let run = &runs[0];
    assert_eq!(run.status, TaskRunStatus::Completed);
    let state = fixture
        .store
        .get_run_state(&run.run_id)?
        .ok_or_else(|| anyhow::anyhow!("original Run disappeared"))?;
    let continuation = state
        .continuation
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("original finite-turn state missing"))?;
    assert!(continuation.active_turn.is_none());
    let ended = continuation
        .last_turn
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("original ended turn missing"))?;
    assert_eq!(ended.turn_id, TURN);
    assert_eq!(ended.status, RunTurnStatus::Ended);
    let events = fixture.store.list_events(&run.run_id, 0)?;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == RuntimeEventKind::RunTurnStarted)
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == RuntimeEventKind::RunTurnFinished)
            .count(),
        1
    );
    assert_eq!(
        ordinary_current_counts(&fixture.database, &fixture.store, &run.run_id)?,
        json!({
            "plans":0,"attempts":0,"todos":0,"sessions":0,"calls":0,"unsettled_calls":0
        }),
        "a Root context scope must not admit or settle a child invocation"
    );
    Ok(run.run_id.clone())
}

#[tokio::test]
async fn actual_root_model_requests_with_same_turn_label_keep_original_project_and_contract()
-> anyhow::Result<()> {
    let first = Fixture::new().await?;
    let second = Fixture::new().await?;
    let gate = Arc::new(Barrier::new(2));
    let first_model = RequestProbe::new(ProbeMode::Todo, Some(gate.clone()));
    let second_model = RequestProbe::new(ProbeMode::Todo, Some(gate));
    let result: futures::future::LocalBoxFuture<'_, anyhow::Result<()>> = Box::pin(async {
        assert_ne!(first.database.database_id(), second.database.database_id());
        prepare_root(&first, "ORIGINAL_ROOT_PROJECT_A_ONLY", first_model.clone()).await?;
        prepare_root(
            &second,
            "ORIGINAL_ROOT_PROJECT_B_ONLY",
            second_model.clone(),
        )
        .await?;
        let (first_receipt, second_receipt) =
            tokio::time::timeout(Duration::from_secs(30), async {
                tokio::join!(Box::pin(first.drive(TURN)), Box::pin(second.drive(TURN)))
            })
            .await?;
        let first_receipt = first_receipt?;
        let second_receipt = second_receipt?;
        let first_requests = assert_actual_requests(
            &first_model,
            "ORIGINAL_ROOT_PROJECT_A_ONLY",
            "ORIGINAL_ROOT_PROJECT_B_ONLY",
            2,
        )?;
        let second_requests = assert_actual_requests(
            &second_model,
            "ORIGINAL_ROOT_PROJECT_B_ONLY",
            "ORIGINAL_ROOT_PROJECT_A_ONLY",
            2,
        )?;
        for (fixture, receipt, requests, foreign) in [
            (&first, &first_receipt, &first_requests, &second),
            (&second, &second_receipt, &second_requests, &first),
        ] {
            let run = assert_original_root_settled(fixture, receipt)?;
            let repository = ToolExecutionRepository::from_database(fixture.database.clone())?;
            let summaries =
                repository.checked_summaries_for_conversation("global", CONVERSATION)?;
            assert_eq!(summaries.len(), 1);
            let summary = &summaries[0];
            assert_eq!(summary.name, "todo_list");
            assert_eq!(summary.status, ToolExecutionStatus::Succeeded);
            assert_eq!(summary.database_id, fixture.database.database_id());
            assert_ne!(summary.database_id, foreign.database.database_id());
            assert_eq!(summary.run_id.as_deref(), Some(run.as_str()));
            assert_eq!(
                summary.owner,
                ToolExecutionOwner::Chat {
                    message_id: TURN.into()
                }
            );
            assert!(
                requests[1]
                    .messages
                    .iter()
                    .any(|message| message.role == echo_agent::llm::types::Role::Tool
                        && message.name.as_deref() == Some("todo_list")),
                "the second actual model request must consume the real tool result"
            );
            fixture.seen.require_success("todo_list")?;
            let replay = fixture.log.replay("global", Some(CONVERSATION), TURN, 0)?;
            assert!(!replay.truncated);
            assert!(
                replay
                    .events
                    .iter()
                    .all(|event| event.workspace_id == "global"
                        && event.conversation_id.as_deref() == Some(CONVERSATION)
                        && event.root_turn_id == TURN)
            );
        }
        Ok::<_, anyhow::Error>(())
    });
    let result = std::panic::AssertUnwindSafe(result).catch_unwind().await;
    if !matches!(&result, Ok(Ok(()))) {
        first.foreground_cancel.cancel();
        second.foreground_cancel.cancel();
    }
    let (first_closed, second_closed) = tokio::join!(first.finish(), second.finish());
    match result {
        Ok(result) => result?,
        Err(panic) => std::panic::resume_unwind(panic),
    }
    first_closed?;
    second_closed?;
    Ok(())
}

fn original_input_identity(
    replay: &ChatEventReplay,
) -> anyhow::Result<crate::hitl::HitlRequestIdentity> {
    let requests = replay
        .events
        .iter()
        .filter_map(|event| match &event.payload {
            ChatDriverEvent::InputRequest {
                identity: Some(identity),
                ..
            } => Some(identity.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        requests.len(),
        1,
        "Root host scope must not create a second HITL request"
    );
    Ok(requests[0].clone())
}

#[tokio::test]
async fn actual_root_host_scope_keeps_one_original_hitl_request_and_settlement()
-> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let probe = RequestProbe::new(ProbeMode::HumanInput, None);
    let result: futures::future::LocalBoxFuture<'_, anyhow::Result<()>> = Box::pin(async {
        prepare_root(&fixture, "ORIGINAL_ROOT_HITL_PROJECT", probe.clone()).await?;
        let channel = Arc::new(
            ChannelHumanLoopProvider::new()
                .with_scope(HitlRequestScope {
                    workspace_id: Some("global".into()),
                    host_generation: Some("global".into()),
                    conversation_id: Some(CONVERSATION.into()),
                    root_turn_id: Some(TURN.into()),
                    turn_id: Some(TURN.into()),
                    ..Default::default()
                })
                .with_journal(fixture.log.clone()),
        );
        let mut prompts = channel.subscribe_prompts();
        let provider: Arc<dyn echo_agent::human_loop::HumanLoopProvider> = channel.clone();
        let answer = async {
            let prompt = prompts.recv().await?;
            let replay = fixture.log.replay("global", Some(CONVERSATION), TURN, 0)?;
            let identity = original_input_identity(&replay)?;
            assert!(prompt.contains(&identity.response_target));
            let pending = fixture
                .log
                .current_hitl_request(&identity)?
                .ok_or_else(|| anyhow::anyhow!("actual request missing from original SQL"))?;
            assert_eq!(pending.status, HitlRequestStatus::Pending);
            assert_eq!(pending.outcome, None);
            assert!(matches!(
                channel.try_resolve_message(&format!(
                    "/reply {} original Root answer",
                    identity.response_target
                )),
                ChannelHumanLoopResolution::Resolved(_)
            ));
            Ok::<_, anyhow::Error>(identity)
        };
        let (receipt, answered) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(
                Box::pin(fixture.drive_with_provider(TURN, Some(provider))),
                answer
            )
        })
        .await?;
        let receipt = receipt?;
        let identity = answered?;
        let run = assert_original_root_settled(&fixture, &receipt)?;
        assert_eq!(identity.kind, HitlRequestKind::Input);
        assert_eq!(identity.scope.workspace_id.as_deref(), Some("global"));
        assert_eq!(identity.scope.host_generation.as_deref(), Some("global"));
        assert_eq!(
            identity.scope.conversation_id.as_deref(),
            Some(CONVERSATION)
        );
        assert_eq!(identity.scope.root_turn_id.as_deref(), Some(TURN));
        assert_eq!(identity.scope.turn_id.as_deref(), Some(TURN));
        assert!(identity.scope.task_id.is_none());
        let settled = fixture
            .log
            .current_hitl_request(&identity)?
            .ok_or_else(|| anyhow::anyhow!("original request disappeared after settlement"))?;
        assert_eq!(settled.status, HitlRequestStatus::Settled);
        assert_eq!(settled.outcome, Some(HitlRequestOutcome::Answered));
        let source = fixture.log.hitl_request_source(&settled.receipt)?;
        assert_eq!(source.workspace_id, "global");
        assert_eq!(source.root_turn_id, TURN);
        assert_eq!(source.turn_id, TURN);
        assert!(
            fixture
                .log
                .active_hitl_requests("global", CONVERSATION, None, 16)?
                .requests
                .is_empty()
        );
        let replay = fixture.log.replay("global", Some(CONVERSATION), TURN, 0)?;
        assert_eq!(original_input_identity(&replay)?, identity);
        let released = replay
            .events
            .iter()
            .filter_map(|event| match &event.payload {
                ChatDriverEvent::HitlRequestReleased {
                    identity,
                    outcome: Some(outcome),
                } => Some((identity, outcome)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            released.len(),
            1,
            "the original request outcome is committed once"
        );
        assert_eq!(released[0], (&identity, &HitlRequestOutcome::Answered));
        assert!(
            matches!(
                prompts.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "one tool request must publish only one original prompt"
        );
        assert!(matches!(
            channel
                .try_resolve_message(&format!("/reply {} late answer", identity.response_target)),
            ChannelHumanLoopResolution::NoPending | ChannelHumanLoopResolution::Rejected(_)
        ));
        fixture.seen.require_success("human_in_loop")?;
        let repository = ToolExecutionRepository::from_database(fixture.database.clone())?;
        let summaries = repository.checked_summaries_for_conversation("global", CONVERSATION)?;
        assert_eq!(summaries.len(), 2);
        let tools = summaries
            .iter()
            .filter(|summary| summary.name == "human_in_loop")
            .collect::<Vec<_>>();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].status, ToolExecutionStatus::Succeeded);
        assert_eq!(tools[0].database_id, fixture.database.database_id());
        assert_eq!(tools[0].run_id.as_deref(), Some(run.as_str()));
        assert_eq!(
            tools[0].owner,
            ToolExecutionOwner::Chat {
                message_id: TURN.into()
            }
        );
        let requests = assert_actual_requests(
            &probe,
            "ORIGINAL_ROOT_HITL_PROJECT",
            "ORIGINAL_ROOT_PROJECT_A_ONLY",
            3,
        )?;
        assert!(
            requests[2]
                .messages
                .iter()
                .filter_map(|message| message.content.as_text())
                .any(|text| text.contains("original Root answer")),
            "the final original model request must consume the selected human answer"
        );
        Ok::<_, anyhow::Error>(())
    });
    let result = std::panic::AssertUnwindSafe(result).catch_unwind().await;
    if !matches!(&result, Ok(Ok(()))) {
        fixture.foreground_cancel.cancel();
    }
    let closed = fixture.finish().await;
    match result {
        Ok(result) => result?,
        Err(panic) => std::panic::resume_unwind(panic),
    }
    closed?;
    Ok(())
}
