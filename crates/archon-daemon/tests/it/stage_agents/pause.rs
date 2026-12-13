//! Pauses that hold stage agents in Aether: every rule of the pause ledger.

use super::{
    RECORD_PLEASE, agent, ended_in_text, kv, resume, resumed, shift_hold, stage_now, unavailable,
    until_held,
};

use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::protocol::{
    AgentHoldState, ClientKind, DaemonStatus, PauseTarget, Reply, RepoRef, Request,
};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, StageRun, StageState};
use archon_daemon::handlers;
use common::Harness;

use crate::common;

pub(super) const HARD: PauseTarget = PauseTarget::Global { hard: true };
pub(super) const GLOBAL: PauseTarget = PauseTarget::Global { hard: false };

pub(super) fn item_of(id: &QueueItemId) -> PauseTarget {
    PauseTarget::Item { item: id.clone() }
}

pub(super) fn pipeline() -> PauseTarget {
    PauseTarget::Pipeline {
        name: common::PIPELINE.into(),
    }
}

pub(super) fn repo(hard: bool) -> PauseTarget {
    PauseTarget::Repo {
        name: RepoRef(common::REPO_NAME.into()),
        hard,
    }
}

pub(super) async fn pause(h: &Harness, target: PauseTarget) -> Result<Reply, ArchonError> {
    h.cli(Request::Pause(target)).await
}

pub(super) async fn lift(h: &Harness, target: PauseTarget) -> Result<Reply, ArchonError> {
    h.cli(Request::Resume(target)).await
}

pub(super) async fn status(h: &Harness) -> DaemonStatus {
    match h.cli(Request::Status(Default::default())).await {
        Ok(Reply::Status(status)) => *status,
        other => panic!("status: {other:?}"),
    }
}

/// A new item whose `implement` stage runs, with the stage and its lead.
pub(super) async fn running_item(h: &Harness, title: &str) -> (QueueItem, StageRun, AetherAgentId) {
    let item = h.enqueue(title).await;
    h.dispatch().await;
    let stage = h.stages(&item.id).await.pop().expect("its first stage");
    assert_eq!(stage.state, StageState::Running, "{stage:?}");
    let lead = agent(&stage);
    (item, stage, lead)
}

/// The ledger's entry of `lead`, as stored.
pub(super) async fn entry(h: &Harness, lead: &AetherAgentId) -> Option<serde_json::Value> {
    let raw = kv(h, &format!("agent_hold:{lead}")).await?;
    Some(serde_json::from_str(&raw).expect("an entry is JSON"))
}

/// How status shows `lead`: its state and what holds it.
pub(super) async fn held(
    h: &Harness,
    lead: &AetherAgentId,
) -> Option<(AgentHoldState, Vec<String>)> {
    let agents = status(h).await.paused_agents;
    let found = agents.into_iter().find(|held| held.agent == *lead)?;
    Some((found.state, found.scopes))
}

fn done(summary: &str) -> StageOutcome {
    StageOutcome::Completed {
        summary: summary.into(),
        structured: None,
    }
}

/// An item pause is a keyed subtree pause of the item's agents, and its
/// resume a keyed subtree resume: the same agent, stage and task go on.
#[tokio::test]
async fn an_item_pause_holds_its_agent_and_resume_continues_the_same_stage() {
    let h = Harness::new().await;
    let (item, stage, lead) = running_item(&h, "paused mid-work").await;
    pause(&h, item_of(&item.id)).await.expect("item pause");

    assert_eq!(h.backend.paused(), vec![lead.clone()]);
    assert_eq!(
        h.backend.pause_keys(&lead),
        vec![format!("archon:pause:{lead}:1")]
    );
    let label = format!("item {}", item.id);
    let now = status(&h).await;
    assert!(
        !now.pause.global && now.pause.pipelines.is_empty() && now.pause.repos.is_empty(),
        "an item pause stops no dispatch: {:?}",
        now.pause
    );
    assert_eq!(now.agent_pauses, vec![label.clone()]);
    assert_eq!(
        held(&h, &lead).await,
        Some((AgentHoldState::Paused, vec![label]))
    );
    h.dispatch().await;
    h.dispatch().await;
    assert_eq!(h.backend.pause_keys(&lead).len(), 1, "a sweep asks nothing");
    assert!(h.backend.resume_keys(&lead).is_empty());

    lift(&h, item_of(&item.id)).await.expect("item resume");
    assert_eq!(
        h.backend.resume_keys(&lead),
        vec![format!("archon:release:{lead}:2")]
    );
    assert!(h.backend.paused().is_empty());
    assert!(h.backend.cancelled().is_empty(), "no agent was stopped");
    assert_eq!(h.backend.requests().len(), 1, "and none was started");
    let after = stage_now(&h, &stage).await;
    assert_eq!(after.state, StageState::Running);
    assert_eq!(after.aether_agent, stage.aether_agent);
    assert_eq!(after.aether_task, stage.aether_task, "where it was");
    assert_eq!(entry(&h, &lead).await, None, "nothing holds it");
    let now = status(&h).await;
    assert!(now.paused_agents.is_empty() && now.agent_pauses.is_empty());
    h.dispatch().await;
    assert_eq!(h.backend.resume_keys(&lead).len(), 1, "resumed once");
}

/// A pipeline pause starts none of the pipeline's items and holds the agents
/// of those that run.
#[tokio::test]
async fn a_pipeline_pause_holds_running_agents_and_starts_no_item() {
    let h = Harness::new().await;
    let (_, stage, lead) = running_item(&h, "runs when the pipeline pauses").await;
    pause(&h, pipeline()).await.expect("pipeline pause");
    assert_eq!(h.backend.paused(), vec![lead.clone()]);
    let label = format!("pipeline {}", common::PIPELINE);
    assert_eq!(status(&h).await.agent_pauses, vec![label.clone()]);
    assert_eq!(
        held(&h, &lead).await,
        Some((AgentHoldState::Paused, vec![label]))
    );
    let waiting = h.enqueue("waits for the pipeline").await;
    h.dispatch().await;
    assert_eq!(h.state(&waiting.id).await, QueueState::Queued);

    lift(&h, pipeline()).await.expect("pipeline resume");
    h.dispatch().await;
    assert_eq!(h.backend.resume_keys(&lead).len(), 1);
    assert!(h.backend.paused().is_empty());
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Running);
    assert_ne!(h.state(&waiting.id).await, QueueState::Queued);
    assert!(
        h.backend
            .pause_keys(&agent(&h.running().await[1]))
            .is_empty()
    );
}

#[tokio::test]
async fn pipeline_pause_and_resume_exclude_an_unrelated_refused_pause() {
    let h = Harness::new().await;
    let (other, _, lead) = running_item(&h, "an item in another pipeline").await;
    let (target, pipeline_lead) = running_direct(&h).await;
    h.backend.fail_next_pause(ArchonError::Invalid(
        "fixture refuses the item pause".into(),
    ));
    let refused = pause(&h, item_of(&other.id))
        .await
        .expect_err("the item's pause failed");
    assert!(matches!(refused, ArchonError::Unavailable(why) if why.contains(lead.as_str())));

    let paused = pause(&h, target.clone()).await;
    assert_eq!(h.backend.paused(), vec![pipeline_lead.clone()]);
    let resumed = lift(&h, target).await;
    assert_eq!(h.backend.resume_keys(&pipeline_lead).len(), 1);
    assert!(h.backend.paused().is_empty());
    assert_eq!(held(&h, &lead).await.unwrap().0, AgentHoldState::Refused);
    assert!(
        matches!((&paused, &resumed), (Ok(Reply::Ok), Ok(Reply::Ok))),
        "{paused:?}, {resumed:?}"
    );
}

#[tokio::test]
async fn pipeline_resume_excludes_an_unrelated_pending_release() {
    let h = Harness::new().await;
    let (other, _, lead) = running_item(&h, "an item with a pending release").await;
    let (target, pipeline_lead) = running_direct(&h).await;
    let item_target = item_of(&other.id);
    pause(&h, item_target.clone())
        .await
        .expect("pause the item");
    pause(&h, target.clone()).await.expect("pause the pipeline");
    h.backend.fail_next_tree_resume(ArchonError::Invalid(
        "fixture refuses the item release".into(),
    ));
    for _ in 0..2 {
        let refused = lift(&h, item_target.clone())
            .await
            .expect_err("item release pending");
        assert!(matches!(refused, ArchonError::Unavailable(why) if why.contains(lead.as_str())));
    }
    let stored = entry(&h, &lead)
        .await
        .expect("the item release is still recorded");
    assert_eq!(stored["pending"]["op"], "release");

    lift(&h, target)
        .await
        .expect("the unrelated pipeline was resumed");
    assert_eq!(h.backend.resume_keys(&pipeline_lead).len(), 1);
    assert_eq!(h.backend.paused(), vec![lead]);
}

async fn running_direct(h: &Harness) -> (PauseTarget, AetherAgentId) {
    let item = h
        .enqueue_in("direct", "an independent pipeline", Default::default())
        .await
        .expect("queue a direct item");
    h.dispatch().await;
    let stage = h.stages(&item.id).await.pop().expect("the direct stage");
    assert_eq!(stage.state, StageState::Running, "{stage:?}");
    assert_eq!(item.pipeline, "direct");
    (
        PauseTarget::Pipeline {
            name: item.pipeline,
        },
        agent(&stage),
    )
}

/// Global and repository pauses keep their meaning: without `--hard` they
/// start no new work and touch no agent.
#[tokio::test]
async fn a_soft_global_or_repository_pause_holds_no_agent() {
    let h = Harness::new().await;
    let (_, _, lead) = running_item(&h, "runs through a soft pause").await;
    for target in [GLOBAL, repo(false)] {
        pause(&h, target.clone()).await.expect("soft pause");
        h.dispatch().await;
        let now = status(&h).await;
        assert!(now.pause.global || !now.pause.repos.is_empty());
        assert!(
            now.agent_pauses.is_empty() && now.paused_agents.is_empty(),
            "{now:?}"
        );
        lift(&h, target).await.expect("soft resume");
    }
    assert!(h.backend.pause_keys(&lead).is_empty());
    assert!(h.backend.resume_keys(&lead).is_empty());
}

/// With `--hard`, a repository pause also holds that repository's agents.
#[tokio::test]
async fn a_hard_repository_pause_holds_the_repository_s_agents() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "runs when its repository pauses").await;
    pause(&h, repo(true)).await.expect("hard repo pause");
    let repo_id = h.item(&item.id).await.repo.expect("a repository item");
    let label = format!("hard repo {repo_id}");
    let now = status(&h).await;
    assert_eq!(now.pause.repos, vec![repo_id]);
    assert_eq!(now.agent_pauses, vec![label.clone()]);
    assert_eq!(
        held(&h, &lead).await,
        Some((AgentHoldState::Paused, vec![label]))
    );
    lift(&h, repo(false)).await.expect("the resume lifts it");
    assert!(h.backend.paused().is_empty());
    assert_eq!(h.backend.resume_keys(&lead).len(), 1);
    let now = status(&h).await;
    assert!(now.pause.repos.is_empty() && now.agent_pauses.is_empty());
}

/// A hard pause and its lift are the operator's: an MCP client and a web
/// device get Forbidden for the global and the repository one alike.
#[tokio::test]
async fn a_hard_pause_and_its_lift_are_forbidden_to_mcp_and_web() {
    let h = Harness::new().await;
    let (_, _, lead) = running_item(&h, "held by the operator only").await;
    let web = |request| handlers::handle(&h.ctx, ClientKind::ArchonWeb, request);
    let forbidden = |answer: Result<Reply, ArchonError>| {
        assert!(
            matches!(answer, Err(ArchonError::Forbidden(_))),
            "{answer:?}"
        );
    };
    for hard in [HARD, repo(true)] {
        forbidden(h.orchestrator(Request::Pause(hard.clone())).await);
        forbidden(web(Request::Pause(hard.clone())).await);
    }
    let now = status(&h).await;
    assert!(!now.pause.global && now.pause.repos.is_empty(), "{now:?}");
    assert!(h.backend.pause_keys(&lead).is_empty());

    for (hard, soft) in [(HARD, GLOBAL), (repo(true), repo(false))] {
        pause(&h, hard.clone()).await.expect("the operator's pause");
        for lifting in [hard, soft.clone()] {
            forbidden(h.orchestrator(Request::Resume(lifting.clone())).await);
            forbidden(web(Request::Resume(lifting)).await);
        }
        assert_eq!(h.backend.paused(), vec![lead.clone()], "it holds");
        lift(&h, soft).await.expect("the operator lifts it");
        assert!(h.backend.paused().is_empty());
    }
    h.orchestrator(Request::Pause(GLOBAL)).await.expect("soft");
    h.orchestrator(Request::Resume(GLOBAL))
        .await
        .expect("a soft pause is anyone's to lift");
}

/// Overlapping scopes pause a tree once, and resume it once: when the last
/// scope holding it lets go.
#[tokio::test]
async fn overlapping_scopes_pause_once_and_resume_when_the_last_lets_go() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "held three ways").await;
    for target in [item_of(&item.id), pipeline(), HARD] {
        pause(&h, target).await.expect("pause");
    }
    assert_eq!(h.backend.pause_keys(&lead).len(), 1, "one pause for three");
    let (state, scopes) = held(&h, &lead).await.expect("held");
    assert_eq!(state, AgentHoldState::Paused);
    assert_eq!(scopes.len(), 3, "{scopes:?}");

    for target in [item_of(&item.id), pipeline()] {
        lift(&h, target).await.expect("resume");
        h.dispatch().await;
        assert!(h.backend.resume_keys(&lead).is_empty(), "still held");
        assert_eq!(h.backend.paused(), vec![lead.clone()]);
    }
    let (_, scopes) = held(&h, &lead).await.expect("held");
    assert_eq!(scopes, vec!["hard global".to_owned()]);
    lift(&h, GLOBAL).await.expect("the last scope");
    assert_eq!(h.backend.resume_keys(&lead).len(), 1, "one resume");
    assert!(h.backend.paused().is_empty());
    assert_eq!(entry(&h, &lead).await, None);
}

/// A pause whose answer was lost is asked again under the key stored before
/// the first call, and Aether replays it: no second key, no second pause.
#[tokio::test]
async fn a_lost_pause_answer_is_asked_again_under_the_same_key() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its pause is not acknowledged").await;
    h.backend.lose_next_pause_reply();
    let unanswered = pause(&h, item_of(&item.id))
        .await
        .expect_err("no answer came");
    let text = unanswered.to_string();
    assert!(
        matches!(unanswered, ArchonError::Unavailable(_))
            && text.contains("1 of 1 held stage agent(s)")
            && text.contains("same key"),
        "{text}"
    );
    let (state, _) = held(&h, &lead).await.expect("on record");
    assert_eq!(state, AgentHoldState::Pausing, "not known to be paused");
    assert_eq!(status(&h).await.agent_pauses.len(), 1, "the scope holds");

    h.dispatch().await;
    let keys = h.backend.pause_keys(&lead);
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert_eq!(keys[0], keys[1], "the retry carries the stored key");
    let (state, _) = held(&h, &lead).await.expect("held");
    assert_eq!(state, AgentHoldState::Paused);
    lift(&h, item_of(&item.id)).await.expect("resume");
    assert_eq!(h.backend.resume_keys(&lead).len(), 1);
}

/// A resume whose answer was lost is settled by what Aether shows: its tree
/// is paused no more, so no second resume lifts a suspension set in between.
#[tokio::test]
async fn a_lost_resume_answer_is_settled_without_a_second_resume() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its resume is not acknowledged").await;
    pause(&h, item_of(&item.id)).await.expect("pause");
    h.backend.lose_next_tree_resume_reply();
    let unanswered = lift(&h, item_of(&item.id)).await.expect_err("no answer");
    assert!(unanswered.to_string().contains("is resumed, but"));
    let (state, scopes) = held(&h, &lead).await.expect("still on record");
    assert_eq!(state, AgentHoldState::Resuming);
    assert_eq!(scopes, vec![format!("a lifted pause (item {})", item.id)]);
    assert!(
        status(&h).await.agent_pauses.is_empty(),
        "the scope is lifted"
    );

    h.backend.suspend(&lead);
    h.dispatch().await;
    h.dispatch().await;
    let keys = h.backend.resume_keys(&lead);
    assert_eq!(keys.len(), 1, "nothing is paused: none is sent {keys:?}");
    assert!(
        h.backend.suspensions_lifted().is_empty(),
        "no resume reaches an agent that is not paused"
    );
    assert_eq!(entry(&h, &lead).await, None);
}

/// A step stored and never sent, as a crash between the two leaves it, is
/// sent by the next daemon under the key it was stored with.
#[tokio::test]
async fn a_restart_between_the_intent_and_the_call_sends_the_stored_key() {
    let mut h = Harness::new().await;
    let (item, stage, lead) = running_item(&h, "paused across a restart").await;
    h.backend.fail_next_pause(unavailable());
    pause(&h, item_of(&item.id)).await.expect_err("not sent");
    let stored = entry(&h, &lead).await.expect("the intent is stored");
    let key = stored["pending"]["key"]
        .as_str()
        .expect("its key")
        .to_owned();
    assert_eq!(stored["pending"]["op"], "pause");
    assert_eq!(
        stored["task"],
        serde_json::json!(stage.aether_task),
        "a pause record names the Aether task"
    );
    assert!(h.backend.paused().is_empty());

    h.restart();
    h.dispatch().await;
    assert_eq!(h.backend.pause_keys(&lead), vec![key.clone(), key]);
    assert_eq!(h.backend.paused(), vec![lead.clone()]);

    h.backend.fail_next_tree_resume(unavailable());
    lift(&h, item_of(&item.id)).await.expect_err("not sent");
    let stored = entry(&h, &lead).await.expect("the release is stored");
    let key = stored["pending"]["key"]
        .as_str()
        .expect("its key")
        .to_owned();
    assert_eq!(stored["pending"]["op"], "release");
    h.restart();
    h.dispatch().await;
    assert_eq!(h.backend.resume_keys(&lead), vec![key.clone(), key]);
    assert!(h.backend.paused().is_empty());
    assert_eq!(entry(&h, &lead).await, None);
}

/// Aether's resume lifts a provider suspension from an agent that is not
/// paused, so an agent whose pause Aether refused is never sent one.
#[tokio::test]
async fn an_agent_whose_pause_was_refused_is_never_resumed() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "suspended on a spent provider").await;
    h.backend.suspend(&lead);
    h.backend.fail_next_pause(ArchonError::Invalid(
        "aether: agent is suspended and cannot be paused".into(),
    ));
    let refused = pause(&h, item_of(&item.id)).await.expect_err("refused");
    assert!(refused.to_string().contains("Aether refused"), "{refused}");
    let (state, _) = held(&h, &lead).await.expect("on record");
    assert_eq!(state, AgentHoldState::Refused);
    h.dispatch().await;
    assert_eq!(
        h.backend.pause_keys(&lead).len(),
        1,
        "a refusal is waited out"
    );

    lift(&h, item_of(&item.id))
        .await
        .expect("nothing to resume");
    h.dispatch().await;
    assert!(h.backend.resume_keys(&lead).is_empty(), "never resumed");
    assert!(h.backend.suspensions_lifted().is_empty());
    assert_eq!(entry(&h, &lead).await, None);
}

/// A pause that got no answer is confirmed under its own key before the
/// release: the agent is resumed only once Archon's pause of it is known.
#[tokio::test]
async fn a_release_confirms_an_unanswered_pause_before_it_resumes() {
    let h = Harness::new().await;
    let (item, _, lead) = running_item(&h, "its pause never reached Aether").await;
    h.backend.fail_next_pause(unavailable());
    pause(&h, item_of(&item.id)).await.expect_err("no answer");
    h.backend.suspend(&lead);

    lift(&h, item_of(&item.id))
        .await
        .expect("confirmed, then resumed");
    let pauses = h.backend.pause_keys(&lead);
    assert_eq!(pauses.len(), 2, "{pauses:?}");
    assert_eq!(pauses[0], pauses[1], "the pause is confirmed under its key");
    assert_eq!(h.backend.resume_keys(&lead).len(), 1);
    assert!(h.backend.paused().is_empty());
    assert!(
        h.backend.suspensions_lifted().is_empty(),
        "the resume met a paused agent, so it lifted no suspension"
    );
}

/// A hard pause Aether follows for one agent only says which did not, keeps
/// its scope with the dispatch flag, and the sweep brings the rest in line.
#[tokio::test]
async fn a_partly_followed_hard_pause_keeps_its_scope_and_converges() {
    let h = Harness::new().await;
    let (_, _, first) = running_item(&h, "first of two").await;
    let (_, _, second) = running_item(&h, "second of two").await;
    h.backend.fail_next_pause(unavailable());
    let partial = pause(&h, HARD).await.expect_err("one did not follow");
    let text = partial.to_string();
    assert!(
        text.contains("dispatch is paused") && text.contains("1 of 2 held stage agent(s)"),
        "{text}"
    );
    let now = status(&h).await;
    assert!(now.pause.global, "the dispatch flag is set");
    assert_eq!(
        now.agent_pauses,
        vec!["hard global".to_owned()],
        "and the hard scope with it"
    );
    assert_eq!(h.backend.paused().len(), 1, "{:?}", h.backend.paused());

    h.dispatch().await;
    let mut paused = h.backend.paused();
    paused.sort();
    let mut both = vec![first.clone(), second.clone()];
    both.sort();
    assert_eq!(paused, both);
    let calls = h.backend.pause_keys(&first).len() + h.backend.pause_keys(&second).len();
    assert_eq!(calls, 3, "only the unanswered one is asked again");

    h.backend.fail_next_tree_resume(unavailable());
    let partial = lift(&h, GLOBAL).await.expect_err("one did not follow");
    assert!(
        partial
            .to_string()
            .contains("dispatch is resumed, but 1 of 2")
    );
    assert!(!status(&h).await.pause.global);
    h.dispatch().await;
    assert!(h.backend.paused().is_empty());
    assert!(status(&h).await.paused_agents.is_empty());
}

/// A stage that ends under a pause has its lead released once, and the
/// stages that start under it are paused by the sweep, each once.
#[tokio::test]
async fn a_stage_ending_or_starting_under_a_pause_is_reconciled_by_the_sweep() {
    let h = Harness::new().await;
    let (item, stage, lead) = running_item(&h, "moves on under a pause").await;
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.settle_running(|_| done("implemented")).await;
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Completed);
    h.dispatch().await;
    h.dispatch().await;

    assert_eq!(h.backend.resume_keys(&lead).len(), 1, "the ended lead goes");
    assert_eq!(entry(&h, &lead).await, None);
    let reviewers: Vec<AetherAgentId> = h.running().await.iter().map(agent).collect();
    assert_eq!(reviewers.len(), 2, "the review stages started");
    for reviewer in &reviewers {
        assert_eq!(h.backend.pause_keys(reviewer).len(), 1, "paused once");
        let (state, _) = held(&h, reviewer).await.expect("held");
        assert_eq!(state, AgentHoldState::Paused);
    }
    lift(&h, item_of(&item.id)).await.expect("item resume");
    h.dispatch().await;
    for reviewer in &reviewers {
        assert_eq!(h.backend.resume_keys(reviewer).len(), 1, "resumed once");
    }
    assert_eq!(h.backend.resume_keys(&lead).len(), 1);
    assert!(h.backend.paused().is_empty());
}

/// An item pause needs an item that runs, and its scope goes with the item.
#[tokio::test]
async fn an_item_pause_needs_a_running_item_and_ends_with_it() {
    let h = Harness::new().await;
    pause(&h, GLOBAL).await.expect("hold dispatch");
    let queued = h.enqueue("not started").await;
    let refused = pause(&h, item_of(&queued.id)).await.expect_err("queued");
    assert!(
        matches!(&refused, ArchonError::Invalid(why) if why.contains("has not started")),
        "{refused:?}"
    );
    for (state, why) in [
        (
            QueueState::Blocked {
                reason: "needs a re-plan".into(),
            },
            "blocked with no run",
        ),
        (QueueState::Queued, "has not started"),
    ] {
        let moved =
            (h.ctx.store.lock().await).transition_item(&queued.id, state, archon_core::now());
        moved.expect("a legal move");
        let refused = pause(&h, item_of(&queued.id)).await.expect_err("no agents");
        assert!(refused.to_string().contains(why), "{refused}");
    }
    lift(&h, GLOBAL).await.expect("dispatch again");
    h.dispatch().await;
    pause(&h, item_of(&queued.id)).await.expect("it runs now");
    assert_eq!(status(&h).await.agent_pauses.len(), 1);

    let cancel = Request::CancelItem {
        item: queued.id.clone(),
        reason: None,
    };
    h.cli(cancel).await.expect("cancel");
    h.dispatch().await;
    let now = status(&h).await;
    assert!(now.agent_pauses.is_empty(), "{:?}", now.agent_pauses);
    assert!(now.paused_agents.is_empty(), "{:?}", now.paused_agents);
    let refused = pause(&h, item_of(&queued.id)).await.expect_err("ended");
    assert!(refused.to_string().contains("has ended"), "{refused}");
}

/// The marker an archond before 1.7.2 left for `pause --hard` is the hard
/// global scope: the sweep takes its agents up, and the operator lifts it.
#[tokio::test]
async fn an_older_hard_pause_marker_is_taken_up_as_the_hard_scope() {
    let h = Harness::new().await;
    let (_, _, lead) = running_item(&h, "paused by an older archond").await;
    {
        let mut store = h.ctx.store.lock().await;
        let mut state = store.pause_state().unwrap();
        state.global = true;
        store.set_pause_state(&state).unwrap();
        store.kv_set("global_pause_hard", "1").unwrap();
    }
    h.dispatch().await;
    assert_eq!(
        status(&h).await.agent_pauses,
        vec!["hard global".to_owned()]
    );
    assert_eq!(h.backend.paused(), vec![lead.clone()]);
    let refused = h.orchestrator(Request::Resume(GLOBAL)).await;
    assert!(
        matches!(refused, Err(ArchonError::Forbidden(_))),
        "{refused:?}"
    );
    lift(&h, GLOBAL).await.expect("the operator lifts it");
    assert_eq!(kv(&h, "global_pause_hard").await, None);
    assert!(h.backend.paused().is_empty());
    assert_eq!(h.backend.resume_keys(&lead).len(), 1);
}

/// While a pause holds a stage that ended in text, no wake is decided for
/// it and its decision window does not run out; the lift opens a new window.
#[tokio::test]
async fn a_paused_stage_takes_no_wake_and_its_decision_waits() {
    let h = Harness::new().await;
    let (item, stage) = ended_in_text(&h).await;
    let lead = agent(&stage);
    pause(&h, item_of(&item.id))
        .await
        .expect_err("an ended turn has nothing running to pause");
    let (state, _) = held(&h, &lead).await.expect("on record");
    assert_eq!(state, AgentHoldState::Refused);

    let refused = h.orchestrator(resume(&stage, RECORD_PLEASE)).await;
    assert!(
        matches!(&refused, Err(ArchonError::Invalid(why)) if why.contains("is paused (item")),
        "{refused:?}"
    );
    assert!(h.backend.reopen_keys().is_empty(), "no wake reached Aether");
    shift_hold(&h, &stage, chrono::Duration::minutes(-1)).await;
    h.dispatch().await;
    assert_eq!(
        stage_now(&h, &stage).await.state,
        StageState::Running,
        "a paused decision does not time out"
    );

    lift(&h, item_of(&item.id)).await.expect("item resume");
    assert!(
        h.backend.resume_keys(&lead).is_empty(),
        "it was never paused"
    );
    h.dispatch().await;
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Running);
    let woken = resumed(&h, &stage, RECORD_PLEASE).await;
    assert_eq!(stage_now(&h, &stage).await.aether_task, woken.task);
}

/// A wake stored before the pause is not asked again while the pause holds,
/// and is applied under its own key once the pause is lifted.
#[tokio::test]
async fn a_stored_wake_waits_for_the_pause_and_is_applied_after_it() {
    let h = Harness::new().await;
    let (item, stage) = ended_in_text(&h).await;
    h.backend.lose_next_reopen_reply();
    h.orchestrator(resume(&stage, RECORD_PLEASE))
        .await
        .expect_err("the answer was lost: the wake stays pending");
    assert_eq!(h.backend.reopen_keys().len(), 1);
    pause(&h, item_of(&item.id)).await.expect("item pause");
    h.dispatch().await;
    h.dispatch().await;
    assert_eq!(h.backend.reopen_keys().len(), 1, "held with the stage");
    assert_eq!(
        stage_now(&h, &stage).await.aether_task,
        stage.aether_task,
        "no task swap under a pause"
    );

    lift(&h, item_of(&item.id)).await.expect("item resume");
    h.dispatch().await;
    let keys = h.backend.reopen_keys();
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert_eq!(keys[0], keys[1], "the wake keeps its key");
    assert_ne!(stage_now(&h, &stage).await.aether_task, stage.aether_task);
    assert_eq!(stage_now(&h, &stage).await.state, StageState::Running);
}

/// A wake in flight and a pause of its stage take turns: the wake commits
/// its task swap first, and the pause that follows records the new task.
#[tokio::test]
async fn a_wake_in_flight_commits_before_a_pause_of_its_stage_is_asked() {
    let h = Harness::new().await;
    let (item, stage) = ended_in_text(&h).await;
    let lead = agent(&stage);
    let gate = h.backend.hold_next_reopen();
    let wake = h.orchestrator(resume(&stage, RECORD_PLEASE));
    let pausing = async {
        until_held(&h, 1).await;
        let opened = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(
                h.backend.pause_keys(&lead).is_empty(),
                "no pause is asked while the wake is in flight"
            );
            gate.add_permits(1);
        };
        tokio::join!(pause(&h, item_of(&item.id)), opened).0
    };
    let (woken, paused) = tokio::join!(wake, pausing);
    let Ok(Reply::AgentResumed(woken)) = woken else {
        panic!("resume_agent: {woken:?}");
    };
    paused.expect("the pause follows the wake");
    assert_eq!(stage_now(&h, &stage).await.aether_task, woken.task);
    let stored = entry(&h, &lead).await.expect("the pause is on record");
    assert_eq!(stored["paused"], true);
    assert_eq!(
        stored["task"],
        serde_json::json!(woken.task),
        "the pause record names the task the wake moved the stage to"
    );
}

/// The other order: a wake asked while a pause of its stage is in flight
/// waits for it, finds the pause on record and is refused, unsent.
#[tokio::test]
async fn a_pause_in_flight_refuses_a_wake_of_its_stage() {
    let h = Harness::new().await;
    let (item, stage) = ended_in_text(&h).await;
    let gate = h.backend.hold_next_pause();
    let pausing = pause(&h, item_of(&item.id));
    let waking = async {
        until_held(&h, 1).await;
        let opened = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(h.backend.reopen_keys().is_empty(), "the wake waits");
            gate.add_permits(1);
        };
        tokio::join!(h.orchestrator(resume(&stage, RECORD_PLEASE)), opened).0
    };
    let (_, refused) = tokio::join!(pausing, waking);
    assert!(
        matches!(&refused, Err(ArchonError::Invalid(why)) if why.contains("is paused")),
        "{refused:?}"
    );
    assert!(h.backend.reopen_keys().is_empty());
    assert_eq!(kv(&h, &format!("wake:{}", stage.id)).await, None);
}
