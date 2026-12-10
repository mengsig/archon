//! Legacy review settings are normalized before admission and when a run resumes.

use archon_core::autonomy::{AutonomyPatch, ReviewLevel};
use archon_core::config::Config;
use archon_core::id::QueueItemId;
use archon_core::model::{Effort, ModelChoice, ModelPlan};
use archon_core::model_tier::{CatalogModel, ModelCatalog, Tier, TierChoice};
use archon_core::plan_origin::{PlanSource, PlanWriter, Sizing};
use archon_core::protocol::{Reply, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::quota::{ProviderHeadroom, QuotaWindow};
use archon_daemon::quota::Reading;
use chrono::TimeDelta;
use serde_json::json;

use crate::common::{self, Harness, MODEL, REPO_NAME, REVIEW_MODEL};

const REVIEW_KEY: &str = "implement.review";
pub(super) const LEGACY_DIRECT: &str = r#"[pipeline]
name = "direct"
description = "One agent makes, checks and commits a change one author can own; Archon ships it"
version = 1
workspace = "worktree"
requires_repo = true

# The item's review level decides how many reviewers the agent delegates to.
[pipeline.review]
level = "none"
stage = "implement"

# Archon ships the commits this stage records; no agent does.
[pipeline.ship]
stage = "implement"

[nudges]
tier = "balanced"
notes = "The cheapest path to a shipped change: one agent, and no review unless the item's review level asks for one. For any change one author can make and check, whatever its size: a fix, a feature, tests, docs, a dependency upgrade, a mechanical sweep. Raise the review level by risk; use adaptive when parts must be integrated, and for work that names concurrency, locking, security or a migration."

[[stage]]
id = "implement"
kind = "work"
prompt = "implement.md"
timeout_minutes = 180
nudge = "The balanced tier at medium effort, high for a larger or subtle change; low only for docs, config or another trivial edit. The agent escalates a change that turns out risky: concurrency, locking, security or a migration; re-queue that on adaptive."
"#;

const LEGACY_IMPLEMENT: &str = r#"# {{task.title}}

{{task.brief}}

Work in `{{workspace}}` on `{{branch}}` (based on `{{base_branch}}`) of
`{{repo.name}}`; never touch the operator's checkout at `{{repo.path}}`.
Attempt {{attempt}}: build on what the branch already holds.

{{feedback}}

Explicit constraints in the request (no sub-agents, no new dependencies,
files not to touch) override this process and your contract's default one.

1. Read the request and every spec, doc or example it cites, then the
   contributor guidance and affected code. Reread no code you hold; that
   never applies to the request or what it cites. If it turns out risky
   (security, concurrency, locking, a data migration, a public API break)
   or reaches into code it depends on beyond the task, commit nothing and
   escalate as your contract says. For concurrency, locking, security or a
   migration, add "re-queue on adaptive" to the error. Size alone is no
   risk: a large mechanical change can stay here.
2. For a visible or measurable change, capture its `before` first, as
   your contract's Summary and evidence section says.
3. Follow local style and cover the change with a focused test. A
   blocking or deadlock test must fail in seconds, never hang.
4. Build, lint, format and test affected code. Fix regressions and report prior failures.
5. Self-check before committing: re-read the request and every spec, doc or
   example it cites, rule by rule against your diff and tests; list each rule
   not yet met, fix it and rerun the affected tests.
6. Commit on `{{branch}}` under the repository's commit rules and its
   configured git identity; do not push. A commit message, like the
   `pr.body`, names no model or tool: no `Co-Authored-By` or "Generated
   with" line. Run the pull-request checks, not the release tier (the fast
   checks where your Checks section says so), once, on the final head, in
   the foreground: never end your turn while a check runs. Capture the
   `after`.
7. When review is required, delegate it with `wait: false` on committed
   changes, even when the request forbids sub-agents: reviewers are the
   gate, not workers. Give the base (`{{base_commit}}`) and head commits,
   changed paths, checks for reviewers to read, not rerun, and the verdict
   your contract shows. First read the change against the brief. Later verify
   open IDs in the fix delta, then glance over the whole change for newly
   evidenced major defects. Paste the contract's reviewer evidence fields and
   round rules.

Finish with `complete_task`: the `structured` data your contract requires,
`pr.summary` and `evidence` included, and a summary of a few lines: what
changed, check results and open issues.
"#;

async fn enqueue(h: &Harness, review: Option<ReviewLevel>) -> QueueItem {
    let plan = ModelPlan(
        [(
            "implement".into(),
            vec![common::choice(MODEL, Effort::Medium)],
        )]
        .into(),
    );
    let mut request = common::enqueue_request(REPO_NAME, "direct", "Legacy direct", plan);
    request.autonomy = AutonomyPatch {
        review,
        ..Default::default()
    };
    match h.cli(Request::Enqueue(request)).await.unwrap() {
        Reply::Item(item) => item,
        other => panic!("unexpected enqueue reply {other:?}"),
    }
}

async fn add_legacy_reviewer(h: &Harness, id: &QueueItemId, tier: Option<TierChoice>) {
    let mut store = h.ctx.store.lock().await;
    let mut item = store.item(id).unwrap();
    assert_eq!(item.pipeline, "direct");
    assert_eq!(item.autonomy.review, ReviewLevel::None);
    let reviewer = ModelChoice {
        model: REVIEW_MODEL.parse().unwrap(),
        effort: Effort::Low,
        tier,
    };
    let mut writer = PlanWriter::new(id, archon_core::now());
    writer.carry(&item.model_plan, id, None, |_| Some(usize::MAX));
    let mut plan = writer.plan().clone();
    plan.0.insert(REVIEW_KEY.into(), vec![reviewer]);
    writer.filled(plan, (PlanSource::Fallback, PlanSource::Fallback));
    item.model_plan = writer.finish(Sizing::Off { policy_cap: None });
    item.model_reasons = Some([(REVIEW_KEY.into(), "Legacy reviewer".into())].into());
    item.autonomy.review = ReviewLevel::Standard;
    store.update_item(&item).unwrap();
}

fn exhaust_reviewer_quota(h: &Harness) {
    let at = archon_core::now();
    let window = QuotaWindow {
        name: "5h".into(),
        window_minutes: Some(300),
        remaining_percent: 0,
        resets_at: Some(at + TimeDelta::hours(1)),
        resets_in_seconds: None,
    };
    h.ctx.quota.set_reading(Reading {
        read_at: at,
        providers: [(
            "codex".into(),
            ProviderHeadroom {
                windows: vec![window],
                observed_at: Some(at),
                age_seconds: Some(0),
                stale: false,
            },
        )]
        .into(),
    });
}

fn assert_normalized(item: &QueueItem) {
    assert_eq!(item.autonomy.review, ReviewLevel::None);
    assert!(item.model_plan.choices_for(REVIEW_KEY).is_none());
    assert!(!item.model_plan.origins(&item.id).contains_key(REVIEW_KEY));
    assert!(item.model_plan.fault(&item.id).is_none());
    assert!(item.model_reasons.as_ref().unwrap().is_empty());
    assert_eq!(
        item.brief
            .matches("its review level was dropped to none")
            .count(),
        1
    );
}

#[tokio::test]
async fn spent_reviewer_quota_does_not_hold_a_queued_legacy_direct_item() {
    let mut config = Config::default();
    config.models.provider_weights.insert("codex".into(), 1);
    config.models.default_provider_weight = Some(0);
    let h = Harness::with_config(config).await;
    h.set_catalog(ModelCatalog::new(vec![
        CatalogModel {
            model: MODEL.parse().unwrap(),
            tier: None,
            is_default: false,
        },
        CatalogModel {
            model: REVIEW_MODEL.parse().unwrap(),
            tier: Some(Tier::Strong),
            is_default: false,
        },
    ]))
    .await;
    let item = enqueue(&h, None).await;
    let tier = TierChoice {
        requested: Tier::Strong,
        provider: None,
        resolved: Tier::Strong,
    };
    add_legacy_reviewer(&h, &item.id, Some(tier)).await;
    exhaust_reviewer_quota(&h);
    h.dispatch().await;
    let stored = h.item(&item.id).await;
    assert!(matches!(stored.state, QueueState::Running { .. }));
    assert_eq!(h.running().await[0].choice.model.to_string(), MODEL);
    assert_normalized(&stored);
}

#[tokio::test]
async fn recovery_normalizes_an_old_running_direct_manifest_once() {
    let mut h = Harness::new().await;
    let item = enqueue(&h, None).await;
    h.dispatch().await;
    let run = h.run(&item.id).await;
    let manifest = h
        .ctx
        .paths
        .data_dir
        .join("pipeline-runs")
        .join(run.id.as_str())
        .join("direct/pipeline.toml");
    let legacy = LEGACY_DIRECT.replace(r#"level = "none""#, r#"level = "standard""#);
    std::fs::write(&manifest, legacy).unwrap();
    std::fs::write(manifest.with_file_name("implement.md"), LEGACY_IMPLEMENT).unwrap();
    add_legacy_reviewer(&h, &item.id, None).await;

    for _ in 0..2 {
        h.restart();
        archon_daemon::executor::recover(&h.ctx).await.unwrap();
        let stored = h.item(&item.id).await;
        assert_eq!(
            stored.state,
            QueueState::Running {
                run: run.id.clone()
            }
        );
        assert_normalized(&stored);
    }

    let stage = h.running().await.remove(0);
    let review = json!({"review": {"verdict": "pass", "reviewers": ["agt_x"]}});
    let outcome = common::delivery::shipped_by(&h, &stage, "Built", review).await;
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    let request = h.backend.requests().pop().expect("the repair request");
    assert!(
        request.objective.contains("this stage takes no review"),
        "{}",
        request.objective
    );
    assert!(
        request.instructions.contains("## Build only"),
        "{}",
        request.instructions
    );
}

#[tokio::test]
async fn recovery_keeps_a_reviewed_frozen_override_named_direct() {
    let mut h = Harness::new().await;
    h.add_pipeline("direct", LEGACY_DIRECT);
    std::fs::write(
        h.repo.join(".archon/pipelines/direct/implement.md"),
        LEGACY_IMPLEMENT,
    )
    .unwrap();
    let item = enqueue(&h, Some(ReviewLevel::Standard)).await;
    h.dispatch().await;
    let run = h.run(&item.id).await;
    h.restart();
    archon_daemon::executor::recover(&h.ctx).await.unwrap();
    let stored = h.item(&item.id).await;
    assert_eq!(stored.state, QueueState::Running { run: run.id });
    assert_eq!(stored.autonomy.review, ReviewLevel::Standard);
    assert_eq!(stored.brief, item.brief);
}
