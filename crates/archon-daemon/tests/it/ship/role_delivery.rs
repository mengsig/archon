//! Under the roles strategy a lead that failed in any words after committing
//! its work settles from Archon's review records, never from its own text.

use super::*;

const SANDBOX: &str = "bwrap: Can't mount proc on /newroot/proc: Operation not permitted";
const GAVE_UP: &str = "Stopped after the reviewer went away";

/// The running lead of a fresh adaptive item: its stage, run and agent.
async fn lead(h: &Harness) -> (QueueItem, PipelineRun, AetherAgentId) {
    let item = crate::executor::adaptive_item(h).await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let agent = stage.aether_agent.clone().expect("a lead agent");
    assert_eq!(stage.run, run.id);
    (item, run, agent)
}

/// A reviewer of `lead`'s whose task failed on the sandbox, as the pump reads it.
async fn failed_reviewer(h: &Harness, lead: &AetherAgentId) {
    let reviewer = h.backend.delegate(lead, REVIEW_MODEL);
    let failed = StageOutcome::Failed {
        error: SANDBOX.into(),
        infra: false,
    };
    h.backend.stop_delegated(&reviewer, failed);
    let event = archon_aether::events::AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: Some(reviewer),
        task: None,
        parent: Some(lead.clone()),
        run: None,
        kind: archon_aether::events::EventKind::TaskFailed {
            error: SANDBOX.into(),
            structured: None,
        },
    };
    crate::review_rounds::handle(h, &event).await;
}

/// A code reviewer of `lead`'s that read `head` and BLOCKED it on one finding.
async fn blocking_reviewer(h: &Harness, lead: &AetherAgentId, head: &Value) {
    let reviewer = h.backend.delegate(lead, REVIEW_MODEL);
    let finding = common::delivery::blocker("the retry loses its pending write");
    let record = json!({"role": "code", "head": head, "scope": [], "findings": [finding]});
    let outcome = StageOutcome::Completed {
        summary: "One blocker.\nVERDICT: BLOCKED".into(),
        structured: Some(record),
    };
    h.backend.complete_delegated_with(&reviewer, outcome);
    executor::reviewer_settled(&h.ctx, lead, &reviewer)
        .await
        .expect("a readable role verdict is read");
}

async fn lead_fails(h: &Harness) {
    let failed = StageOutcome::Failed {
        error: GAVE_UP.into(),
        infra: false,
    };
    h.settle_running(|_| failed.clone()).await;
    h.dispatch().await;
}

#[tokio::test]
async fn infra_only_reviews_and_a_committed_head_deliver_with_the_outage_note() {
    let h = Harness::roles().await;
    let gh = FakeGh::install(&h);
    let (item, run, agent) = lead(&h).await;
    let built = change(&run.workspace);
    failed_reviewer(&h, &agent).await;
    lead_fails(&h).await;

    let summary = succeeded(&h, &item).await;
    assert!(summary.contains("delivered unreviewed"), "{summary}");
    assert!(
        !summary.contains(GAVE_UP),
        "Archon's records decide: {summary}"
    );
    assert_eq!(
        pushed(&origin_of(&h), &run.branch).as_deref(),
        built["commit"].as_str()
    );
    assert!(gh.pr_labels(1).1.contains("Review could not be completed"));
    assert!(!gh.is_draft(1), "no open blocker, no draft");
}

#[tokio::test]
async fn an_outage_beside_an_open_blocker_delivers_a_draft_listing_it() {
    let h = Harness::roles().await;
    let gh = FakeGh::install(&h);
    let (item, run, agent) = lead(&h).await;
    let built = change(&run.workspace);
    blocking_reviewer(&h, &agent, &built["commit"]).await;
    failed_reviewer(&h, &agent).await;
    lead_fails(&h).await;

    succeeded(&h, &item).await;
    assert!(
        gh.is_draft(1),
        "open blockers take precedence over the outage"
    );
    let body = gh.pr_labels(1).1;
    let listed = "## Review blockers\n\n    agt_00000000000000000000000001:1: the retry loses";
    assert!(
        body.contains(listed),
        "the draft lists the open finding by ID: {body}"
    );
    let stage = h.stages(&item.id).await.remove(0);
    let note = stage.summary.expect("a settled stage");
    assert!(note.contains("draft with open blockers"), "{note}");
    h.dispatch().await;
    assert_eq!(
        h.stages(&item.id).await.len(),
        1,
        "no fix round after a draft"
    );
}

#[tokio::test]
async fn an_outage_without_committed_work_leaves_the_failure() {
    let h = Harness::roles().await;
    let gh = FakeGh::install(&h);
    let (item, _, agent) = lead(&h).await;
    failed_reviewer(&h, &agent).await;
    lead_fails(&h).await;

    let error = failed(&h, &item).await;
    assert!(error.contains(GAVE_UP), "{error}");
    assert_eq!(gh.count("pr create"), 0);
}

/// The legacy knob keeps the old gate: a lead's failure in its own words stands.
#[tokio::test]
async fn the_legacy_strategy_leaves_an_unreported_outage_failed() {
    let h = Harness::new().await;
    assert_eq!(
        h.ctx.config.review.strategy,
        archon_core::config::ReviewStrategy::Legacy
    );
    let gh = FakeGh::install(&h);
    let (item, run, agent) = lead(&h).await;
    change(&run.workspace);
    failed_reviewer(&h, &agent).await;
    lead_fails(&h).await;

    let error = failed(&h, &item).await;
    assert!(error.contains(GAVE_UP), "{error}");
    assert_eq!(gh.count("pr create"), 0);
}

/// Aether's `agent.created` for `child`, a reviewer `lead` delegated.
fn reviewer_created(
    lead: &AetherAgentId,
    child: &AetherAgentId,
) -> archon_aether::events::AetherEvent {
    archon_aether::events::AetherEvent {
        seq: 2,
        at: archon_core::now(),
        agent: Some(child.clone()),
        task: None,
        parent: Some(lead.clone()),
        run: None,
        kind: archon_aether::events::EventKind::AgentCreated {
            model: common::MODEL.parse().expect("model"),
            name: "reviewer".into(),
        },
    }
}

/// The item's budget lives in the store, not the run: three heads spent by
/// earlier attempts refuse a reviewer of a new head in a fresh run, after a restart.
#[tokio::test]
async fn a_spent_item_budget_refuses_a_reviewer_of_a_new_head_after_a_restart() {
    let mut h = Harness::roles().await;
    let (item, run, agent) = lead(&h).await;
    let heads: Vec<String> = (1..=3).map(|n| format!("{n:040}")).collect();
    let spent = json!({"heads": heads, "spawns": []}).to_string();
    let key = format!("review_budget:{}", item.id);
    h.ctx.store.lock().await.kv_set(&key, &spent).unwrap();
    h.restart();
    executor::recover(&h.ctx).await.unwrap();
    change(&run.workspace);

    let fake = common::connect_aether_for_delegations(&h).await;
    let reviewer = h.backend.delegate(&agent, common::MODEL);
    let mut held = archon_aether::fake::agent(reviewer.as_str(), None);
    held["role"] = json!("reviewer");
    held["model"] = json!({"provider": "claude-code", "model": "claude-sonnet-5"});
    held["config"] = json!({"effort": "medium"});
    fake.set_default(
        "get_agent",
        archon_aether::fake::Scripted::reply("agent", held),
    );
    fake.set_default(
        "cancel",
        archon_aether::fake::Scripted::reply("ok", json!(true)),
    );
    crate::review_rounds::handle(&h, &reviewer_created(&agent, &reviewer)).await;

    let cancels = fake.received_named("cancel");
    let cancel = cancels
        .iter()
        .find(|frame| frame["agent"] == reviewer.as_str());
    let cancel = cancel.expect("the reviewer past the budget is cancelled");
    let why = cancel["reason"].as_str().unwrap_or_default();
    assert!(why.contains("review budget is spent"), "{why}");
    assert_eq!(
        h.kv(&key).await.as_deref(),
        Some(spent.as_str()),
        "a refused reviewer costs nothing"
    );
}
