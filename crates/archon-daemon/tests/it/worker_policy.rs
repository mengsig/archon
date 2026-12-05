//! A delegating stage lead's workers: the delegation policy Archon sends
//! Aether, the worker rule in its contract, and the note `get_item` shows
//! when the model policy leaves the lead no permitted worker. The worker cases
//! run on [`STAFFED`], the `alone` cases on [`SOLO`], and built-in `adaptive`
//! leads are offered builders and, by default, peer messaging.

use archon_core::autonomy::{AutonomyPatch, ReviewLevel};
use archon_core::config::Config;
use archon_core::delegation::WorkerChoice;
use archon_core::delegation::WorkerPolicy;
use archon_core::model::{Effort, ModelChoice, ModelPlan, ModelRef};
use archon_core::model_tier::{CatalogModel, ModelCatalog, Tier};
use archon_core::ports::SpawnRequest;
use archon_core::protocol::{EnqueueRequest, ItemDetail, Reply, RepoRef, Request};
use archon_core::queue::QueueItem;

use crate::common::delivery::add_origin;
use crate::common::{Harness, MODEL, REVIEW_MODEL, choice, completed};
use crate::executor::{DRAFTED_THEN_LED, led_item, seed_review_catalog};

/// The shape `adaptive` had before its lead built alone: one delegating
/// lead with a balanced worker default, holding the review, Archon shipping.
const STAFFED: &str = r#"[pipeline]
name = "staffed"
description = "a lead with workers builds and reviews; Archon ships"
version = 1
workspace = "worktree"
requires_repo = true

[pipeline.review]
level = "standard"
stage = "build"

[pipeline.ship]
stage = "build"

[pipeline.workers]
tier = "balanced"
effort = "medium"
max_parallel = 2

[[stage]]
id = "build"
kind = "work"
prompt = "implement.md"
allow_delegation = true
"#;

/// [`STAFFED`] with `alone = true`: its lead builds alone and delegates only
/// its reviewers.
const SOLO: &str = r#"[pipeline]
name = "solo"
description = "a lead builds alone and has it reviewed; Archon ships"
version = 1
workspace = "worktree"
requires_repo = true
alone = true

[pipeline.review]
level = "standard"
stage = "build"

[pipeline.ship]
stage = "build"

[[stage]]
id = "build"
kind = "work"
prompt = "implement.md"
allow_delegation = true
"#;

const FAST: &str = "codex/gpt-5-mini";
const OTHER_BALANCED: &str = "codex/gpt-5-balanced";

async fn detail(h: &Harness, item: &QueueItem) -> Box<ItemDetail> {
    let reply = h
        .cli(Request::GetItem {
            item: item.id.clone(),
        })
        .await;
    let Reply::ItemDetail(detail) = reply.unwrap() else {
        panic!("item detail expected");
    };
    detail
}

async fn set_catalog(h: &Harness, models: &[(&str, Tier)]) {
    let models = models
        .iter()
        .map(|(model, tier)| CatalogModel {
            model: model.parse().unwrap(),
            tier: Some(*tier),
            is_default: false,
        })
        .chain(
            [MODEL, REVIEW_MODEL]
                .into_iter()
                .filter(|id| !models.iter().any(|(name, _)| name == id))
                .map(|id| CatalogModel {
                    model: id.parse().unwrap(),
                    tier: None,
                    is_default: false,
                }),
        )
        .collect();
    h.set_catalog(ModelCatalog::new(models)).await;
}

fn allowing(models: &[&str]) -> Config {
    let mut config = Config::default();
    config.models.allow = models.iter().map(|m| m.parse().unwrap()).collect();
    config
}

/// A [`STAFFED`] item, dispatched, with its build lead on [`MODEL`].
async fn staffed_item(h: &Harness) -> QueueItem {
    build_lead(h, plan_of(&[("build", MODEL)])).await.0
}

/// Enqueue a [`STAFFED`] item under `plan` and dispatch its build lead.
async fn build_lead(h: &Harness, plan: ModelPlan) -> (QueueItem, SpawnRequest) {
    add_origin(h);
    h.add_pipeline("staffed", STAFFED);
    let item = h.enqueue_in("staffed", "a change", plan).await.unwrap();
    h.dispatch().await;
    let requests = h.backend.requests();
    assert_eq!(requests.len(), 1, "the build lead spawned");
    assert!(!requests[0].leaf, "the build lead delegates");
    (item, requests[0].clone())
}

fn plan_of(entries: &[(&str, &str)]) -> ModelPlan {
    let entry =
        |(key, model): &(&str, &str)| ((*key).to_owned(), vec![choice(model, Effort::Medium)]);
    ModelPlan(entries.iter().map(entry).collect())
}

/// The `Workers` line of a lead's contract.
fn worker_line(request: &SpawnRequest) -> &str {
    let at = request
        .instructions
        .find("- Workers (")
        .expect("a worker rule");
    request.instructions[at..].lines().next().unwrap()
}

/// A delegating lead is sent its pipeline's worker default as Aether's
/// delegation policy, the balanced tier resolved to the model the allowlist
/// permits, its reviewers bounded to the model its contract names, and its
/// contract and `get_item` say so.
#[tokio::test]
async fn a_staffed_lead_is_sent_balanced_workers_and_its_reviewer_as_its_policy() {
    let mut config = Config::default();
    config.models.allow = vec![MODEL.parse().unwrap(), REVIEW_MODEL.parse().unwrap()];
    config.models.max_effort = Some(Effort::High);
    let h = Harness::with_config(config).await;
    seed_review_catalog(&h).await;
    let item = staffed_item(&h).await;
    let build = h.backend.requests()[0].clone();
    let policy = build
        .delegation_policy
        .expect("a delegating lead is bounded");
    let allowed = ModelChoice::pinned(MODEL.parse().unwrap(), Effort::Medium);
    assert_eq!(policy.workers, [WorkerChoice::from_plan(&allowed)]);
    assert_eq!(
        (policy.default_tier, policy.max_effort, policy.max_parallel),
        (Some(Tier::Balanced), Some(Effort::Medium), Some(2))
    );
    assert_eq!(policy.exempt_roles, ["reviewer"]);
    assert!(!policy.exempt_models.is_empty(), "{policy:?}");
    let named = policy.exempt_models[0].to_string();
    assert!(
        build.instructions.contains("allowed models (") && build.instructions.contains(&named),
        "the contract names the reviewers the policy allows: {}",
        build.instructions
    );
    let rule = format!(
        "- Workers (every child but a reviewer): each worker on {MODEL} at effort medium, \
         at most 2 at once."
    );
    assert!(build.instructions.contains(&rule), "{}", build.instructions);
    let shown = &detail(&h, &item).await.worker_policies["build"];
    assert_eq!(shown.workers, policy.workers);
    assert!(
        shown.exempt_models.is_empty(),
        "reviewers are bounded at spawn"
    );
}

/// No permitted catalog model sits at or below the balanced worker default:
/// the workers fall back to a pinned permitted model, and the lead's policy
/// still exempts reviewers on the model its contract names, and only those.
#[tokio::test]
async fn a_worker_fallback_keeps_the_lead_s_reviewer_exemptions() {
    let mut config = Config::default();
    config.models.allow = vec![MODEL.parse().unwrap(), REVIEW_MODEL.parse().unwrap()];
    let h = Harness::with_config(config).await;
    let strong = |model: &str| CatalogModel {
        model: model.parse().unwrap(),
        tier: Some(Tier::Strong),
        is_default: false,
    };
    let catalog = ModelCatalog::new(vec![strong(MODEL), strong(REVIEW_MODEL)]);
    h.set_catalog(catalog).await;
    staffed_item(&h).await;
    let build = h.backend.requests()[0].clone();
    let policy = build
        .delegation_policy
        .expect("a delegating lead is bounded");
    let allowed: [ModelRef; 2] = [MODEL.parse().unwrap(), REVIEW_MODEL.parse().unwrap()];
    assert_eq!(policy.workers.len(), 1, "{policy:?}");
    let pinned = policy.workers[0].model.as_ref().expect("a pinned fallback");
    assert!(allowed.contains(pinned) && policy.workers[0].tier.is_none());
    assert_eq!(
        pinned.to_string(),
        REVIEW_MODEL,
        "the permitted model but the lead's own"
    );
    assert_eq!(
        (policy.workers[0].effort, policy.max_parallel),
        (Effort::Low, Some(1)),
        "the narrowest policy: one worker at the lowest effort"
    );
    assert_eq!(policy.exempt_roles, ["reviewer"]);
    assert!(!policy.exempt_models.is_empty(), "{policy:?}");
    assert!(
        policy.exempt_models.iter().all(|m| allowed.contains(m)),
        "{policy:?}"
    );
    let named = policy.exempt_models[0].to_string();
    assert!(
        build
            .instructions
            .contains("Delegate every reviewer with role `reviewer`. Choose the initial")
            && build.instructions.contains(&named),
        "the contract names the reviewers the policy exempts: {}",
        build.instructions
    );
}

/// The repository denies the reviewer the item's plan named once its first
/// stage ran: the lead's spawn does not panic, and exempts no denied model.
#[tokio::test]
async fn a_named_reviewer_denied_mid_run_is_left_out_of_the_lead_s_policy() {
    let mut config = Config::default();
    config.models.allow = vec![MODEL.parse().unwrap(), REVIEW_MODEL.parse().unwrap()];
    let h = Harness::with_config(config).await;
    seed_review_catalog(&h).await;
    let bounded = DRAFTED_THEN_LED.replace(
        "[pipeline.review]",
        "[pipeline.workers]\ntier = \"balanced\"\n\n[pipeline.review]",
    );
    h.add_pipeline("drafted", &bounded);
    let planned = |stage: &str, model| (stage.to_owned(), vec![choice(model, Effort::Medium)]);
    let plan = ModelPlan(
        [
            planned("draft", MODEL),
            planned("build", MODEL),
            planned("build.review", REVIEW_MODEL),
        ]
        .into(),
    );
    let item = h
        .enqueue_in("drafted", "a reviewed change", plan)
        .await
        .unwrap();
    h.dispatch().await;
    assert_eq!(h.backend.requests().len(), 1, "the draft spawned");
    h.repo_config(&format!("[models]\ndeny = [\"{REVIEW_MODEL}\"]\n"));
    h.settle_running(|_| completed("drafted")).await;
    h.dispatch().await;
    let denied: ModelRef = REVIEW_MODEL.parse().unwrap();
    let requests = h.backend.requests();
    let state = h.state(&item.id).await;
    assert_eq!(requests.len(), 2, "the lead spawned: {state:?}");
    let policy = requests[1]
        .delegation_policy
        .clone()
        .expect("a bounded lead");
    assert_eq!(policy.exempt_roles, ["reviewer"]);
    assert!(!policy.exempt_models.contains(&denied), "{policy:?}");
}

/// A plan's `<stage>.workers` replaces the pipeline default.
#[tokio::test]
async fn a_planned_workers_key_replaces_the_default_and_no_default_sends_none() {
    let h = Harness::new().await;
    add_origin(&h);
    h.add_pipeline("staffed", STAFFED);
    let low = choice(MODEL, Effort::Low);
    let plan = ModelPlan(
        [
            ("build".to_owned(), vec![choice(MODEL, Effort::Medium)]),
            (archon_core::model::workers_key("build"), vec![low.clone()]),
        ]
        .into(),
    );
    h.enqueue_in("staffed", "a planned change", plan)
        .await
        .unwrap();
    h.dispatch().await;
    let build = h.backend.requests()[0].clone();
    let policy = build
        .delegation_policy
        .expect("a delegating lead is bounded");
    assert_eq!(policy.workers, [WorkerChoice::from_plan(&low)]);
    assert_eq!(policy.max_effort, Some(Effort::Low));
    assert_eq!(policy.max_parallel, Some(2), "the pipeline's cap stays");
}

/// An old item, or a pipeline of the user's own, with no worker default:
/// the lead is sent no policy and no worker rule, and gets no note, as before.
#[tokio::test]
async fn a_lead_with_no_worker_policy_keeps_the_current_behaviour() {
    let h = Harness::new().await;
    let item = led_item(&h).await;
    let lead = h.backend.requests()[0].clone();
    assert!(!lead.leaf, "the lead delegates");
    assert_eq!(lead.delegation_policy, None);
    assert!(
        !lead.instructions.contains("- Workers ("),
        "{}",
        lead.instructions
    );
    assert!(detail(&h, &item).await.stage_notes.is_empty());
}

/// The repository caps effort at low: the pipeline's medium worker default
/// is capped, in the policy Aether is sent and in the lead's contract alike.
#[tokio::test]
async fn a_low_effort_cap_clamps_the_medium_worker_default_in_policy_and_contract() {
    let mut config = Config::default();
    config.models.max_effort = Some(Effort::Low);
    let h = Harness::with_config(config).await;
    seed_review_catalog(&h).await;
    let plan = ModelPlan([("build".to_owned(), vec![choice(MODEL, Effort::Low)])].into());
    let (item, build) = build_lead(&h, plan).await;
    let policy = build
        .delegation_policy
        .clone()
        .expect("a delegating lead is bounded");
    assert_eq!(
        policy.workers,
        [WorkerChoice::of_tier(Tier::Balanced, Effort::Low)]
    );
    assert_eq!(policy.max_effort, Some(Effort::Low));
    let line = worker_line(&build);
    assert!(
        line.contains("each worker on the balanced tier at effort low, at most 2 at once"),
        "{line}"
    );
    assert!(!line.contains("medium"), "{line}");
    assert!(
        detail(&h, &item).await.stage_notes.is_empty(),
        "nothing fell back"
    );
}

/// An empty catalog (a failed refresh), an allowlist and pinned stage
/// models: no worker is permitted, yet the lead still spawns, exempting its
/// planned reviewer, and its contract and `get_item` say it works alone.
#[tokio::test]
async fn an_untiered_catalog_under_an_allowlist_leaves_the_lead_alone_with_its_reviewers() {
    let h = Harness::with_config(allowing(&[MODEL, REVIEW_MODEL])).await;
    set_catalog(&h, &[]).await;
    let plan = plan_of(&[("build", MODEL), ("build.review", REVIEW_MODEL)]);
    let (item, build) = build_lead(&h, plan).await;
    let policy = build
        .delegation_policy
        .clone()
        .expect("a lead alone is still bounded");
    assert!(
        policy.workers.is_empty(),
        "no worker, never the lead's own model: {policy:?}"
    );
    assert_eq!(
        (policy.max_effort, policy.max_parallel),
        (Some(Effort::Low), Some(1))
    );
    assert_eq!(policy.exempt_roles, ["reviewer"]);
    let reviewer: ModelRef = REVIEW_MODEL.parse().unwrap();
    assert_eq!(policy.exempt_models, [reviewer]);
    let line = worker_line(&build);
    assert!(line.contains("): none. Do the work yourself"), "{line}");
    assert!(
        line.contains("(the model policy permits none of: "),
        "{line}"
    );
    let shown = detail(&h, &item).await;
    let build_run = shown.stages.iter().find(|s| s.stage_id == "build").unwrap();
    let note = &shown.stage_notes[&build_run.id];
    assert!(
        note.starts_with("no permitted worker model resolved (the model policy permits none of"),
        "{note}"
    );
    assert!(note.ends_with("; the lead works alone"), "{note}");
    assert!(
        line.contains(note.as_str()),
        "the contract and get_item agree: {line}"
    );
}

/// An allowlist that leaves the balanced model out: the balanced default
/// resolves to the permitted fast model, and the balanced model is neither
/// instructed nor authorized.
#[tokio::test]
async fn an_allowlist_without_the_balanced_model_neither_instructs_nor_authorizes_it() {
    let h = Harness::with_config(allowing(&[MODEL, FAST, REVIEW_MODEL])).await;
    set_catalog(
        &h,
        &[
            (OTHER_BALANCED, Tier::Balanced),
            (FAST, Tier::Fast),
            (MODEL, Tier::Strong),
        ],
    )
    .await;
    let (item, build) = build_lead(&h, plan_of(&[("build", MODEL)])).await;
    let policy = build
        .delegation_policy
        .clone()
        .expect("a delegating lead is bounded");
    let fast = ModelChoice::pinned(FAST.parse().unwrap(), Effort::Medium);
    assert_eq!(
        policy.workers,
        [WorkerChoice::from_plan(&fast)],
        "no bare tier Aether could place"
    );
    let wire = serde_json::to_string(&policy).unwrap();
    assert!(!wire.contains(OTHER_BALANCED), "{wire}");
    assert!(
        !build.instructions.contains(OTHER_BALANCED),
        "{}",
        build.instructions
    );
    let line = worker_line(&build);
    assert!(
        line.contains(&format!("each worker on {FAST} at effort medium")),
        "{line}"
    );
    assert!(detail(&h, &item).await.stage_notes.is_empty());
}

/// A lead on a model the catalog does not rank: its workers resolve from the
/// catalog as for any lead, and when nothing else is permitted it works
/// alone rather than cloning itself.
#[tokio::test]
async fn a_lead_with_no_catalog_tier_is_never_its_own_worker() {
    let h = Harness::with_config(allowing(&[MODEL, FAST])).await;
    set_catalog(&h, &[(FAST, Tier::Fast), (REVIEW_MODEL, Tier::Balanced)]).await;
    let (_, build) = build_lead(&h, plan_of(&[("build", MODEL)])).await;
    let policy = build
        .delegation_policy
        .clone()
        .expect("a delegating lead is bounded");
    let fast = ModelChoice::pinned(FAST.parse().unwrap(), Effort::Medium);
    assert_eq!(policy.workers, [WorkerChoice::from_plan(&fast)]);

    let h = Harness::with_config(allowing(&[MODEL])).await;
    set_catalog(&h, &[(FAST, Tier::Fast), (REVIEW_MODEL, Tier::Balanced)]).await;
    let (item, build) = build_lead(&h, plan_of(&[("build", MODEL)])).await;
    let policy = build
        .delegation_policy
        .clone()
        .expect("a lead alone is still bounded");
    assert!(
        policy.workers.is_empty(),
        "never the lead's own model: {policy:?}"
    );
    assert!(
        !worker_line(&build).contains(MODEL),
        "{}",
        worker_line(&build)
    );
    let shown = detail(&h, &item).await;
    let note = shown
        .stage_notes
        .values()
        .next()
        .expect("the fallback is noted");
    assert!(
        note.contains("(the model policy permits none of: "),
        "{note}"
    );
}

/// The lead's own model is the only permitted catalog model: the fallback
/// never picks it, so the lead works alone, reviewers still exempt.
#[tokio::test]
async fn a_lead_that_is_the_only_permitted_catalog_model_works_alone() {
    let h = Harness::with_config(allowing(&[MODEL, REVIEW_MODEL])).await;
    set_catalog(&h, &[(MODEL, Tier::Strong)]).await;
    let plan = plan_of(&[("build", MODEL), ("build.review", REVIEW_MODEL)]);
    let (item, build) = build_lead(&h, plan).await;
    let policy = build
        .delegation_policy
        .clone()
        .expect("a lead alone is still bounded");
    assert!(
        policy.workers.is_empty(),
        "never the lead's own model: {policy:?}"
    );
    assert_eq!(
        policy.default_tier,
        Some(Tier::Fast),
        "Aether's tier rule, narrowest"
    );
    assert_eq!(policy.exempt_roles, ["reviewer"]);
    assert!(worker_line(&build).contains("): none. Do the work yourself"));
    let shown = detail(&h, &item).await;
    let note = shown
        .stage_notes
        .values()
        .next()
        .expect("the fallback is noted");
    assert!(note.ends_with("; the lead works alone"), "{note}");
}

/// A stage whose agent cannot delegate never uses its `<stage>.workers`
/// choice: a worker pin that left the catalog mid-run never holds it.
#[tokio::test]
async fn a_leaf_stage_runs_though_its_unused_worker_pin_left_the_catalog() {
    const RETIRING: &str = "codex/retiring";
    let h = Harness::new().await;
    set_catalog(&h, &[(RETIRING, Tier::Balanced)]).await;
    let mut plan = crate::common::plan();
    let low = choice(RETIRING, Effort::Low);
    plan.0
        .insert(archon_core::model::workers_key("review"), vec![low]);
    let item = h.enqueue_with("a leaf review", plan).await.unwrap();
    h.dispatch().await;
    assert_eq!(h.running().await.len(), 1, "implement runs");
    set_catalog(&h, &[]).await;

    h.settle_running(|_| completed("implemented")).await;
    h.dispatch().await;
    let reviews = h.running().await;
    assert_eq!(reviews.len(), 2, "{:?}", h.state(&item.id).await);
    assert!(reviews.iter().all(|stage| stage.stage_id == "review"));
    let requests = h.backend.requests();
    assert!(
        requests.iter().all(|request| request.leaf),
        "no review delegates"
    );
}

/// Enqueue an item of `pipeline` at review `level` under `plan` and dispatch its lead.
async fn lead_of(h: &Harness, pipeline: &str, plan: ModelPlan, level: ReviewLevel) -> SpawnRequest {
    add_origin(h);
    let request = EnqueueRequest {
        intent: None,
        onto: None,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(crate::common::REPO_NAME.into())),
        pipeline: Some(pipeline.into()),
        title: format!("a {pipeline} change"),
        brief: format!("brief for a {pipeline} change"),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: plan.into(),
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: AutonomyPatch {
            review: Some(level),
            ..Default::default()
        },
        origin: None,
    };
    let reply = h.cli(Request::Enqueue(request)).await.unwrap();
    assert!(matches!(reply, Reply::Item(_)), "enqueued: {reply:?}");
    h.dispatch().await;
    let requests = h.backend.requests();
    assert_eq!(requests.len(), 1, "the build lead spawned");
    requests[0].clone()
}

/// An `alone` lead builds alone at every review level: it is sent no worker,
/// its contract never mentions one, and it still owes the level's reviewers.
/// A plan naming `build.workers` still loads and is ignored.
#[tokio::test]
async fn an_alone_lead_builds_alone_and_owes_only_its_reviewers() {
    for (level, owed) in [
        (
            ReviewLevel::Standard,
            "reviewed by one persistent reviewer agent you delegate to",
        ),
        (
            ReviewLevel::Strict,
            "reviewed by 2 persistent reviewer agents you delegate to",
        ),
    ] {
        let h = Harness::with_config(allowing(&[MODEL, FAST, REVIEW_MODEL])).await;
        set_catalog(&h, &[(FAST, Tier::Fast), (REVIEW_MODEL, Tier::Balanced)]).await;
        h.add_pipeline("solo", SOLO);
        let plan = plan_of(&[("build", MODEL), ("build.workers", FAST)]);
        let lead = lead_of(&h, "solo", plan, level).await;
        assert!(!lead.leaf, "the lead delegates its reviewers");
        let policy = lead.delegation_policy.clone().expect("a bounded lead");
        assert!(policy.workers.is_empty(), "{policy:?}");
        assert_eq!(
            WorkerPolicy {
                exempt_roles: Vec::new(),
                exempt_models: Vec::new(),
                ..policy.clone()
            },
            WorkerPolicy::alone()
        );
        assert_eq!(policy.exempt_roles, ["reviewer"]);
        let contract = &lead.instructions;
        assert!(contract.contains(owed), "{level:?}: {contract}");
        assert!(contract.contains("- Delegate every reviewer with role `reviewer`"));
        assert!(
            contract.contains("Do this stage's own work yourself, in this one context"),
            "{contract}"
        );
        assert!(!contract.to_lowercase().contains("worker"), "{contract}");
        assert!(!contract.contains("integrate_workspace"), "{contract}");
        assert!(!contract.contains("## Builders"), "{contract}");
    }
}

/// An `alone` plan whose `build.workers` pin has left the catalog still
/// dispatches: the pin is never used, so it is neither resolved nor repaired.
#[tokio::test]
async fn an_alone_lead_runs_though_its_ignored_worker_pin_left_the_catalog() {
    const RETIRING: &str = "codex/retiring";
    let h = Harness::new().await;
    set_catalog(&h, &[(RETIRING, Tier::Balanced)]).await;
    add_origin(&h);
    h.add_pipeline("solo", SOLO);
    let plan = plan_of(&[("build", MODEL), ("build.workers", RETIRING)]);
    let item = h.enqueue_in("solo", "a change", plan).await.unwrap();
    set_catalog(&h, &[(FAST, Tier::Fast)]).await;
    h.dispatch().await;
    let requests = h.backend.requests();
    assert_eq!(
        requests.len(),
        1,
        "the lead spawned: {:?}",
        h.state(&item.id).await
    );
    let policy = requests[0]
        .delegation_policy
        .clone()
        .expect("a bounded lead");
    assert!(policy.workers.is_empty(), "{policy:?}");
    let stored = h.item(&item.id).await.model_plan;
    let kept = stored.plan().choices_for("build.workers").unwrap();
    assert_eq!(kept[0].model.to_string(), RETIRING, "kept as stored");
}

/// The adaptive lead's contract, with `[limits] peer_messaging` as given.
async fn adaptive_contract(peer_messaging: bool) -> SpawnRequest {
    let mut config = allowing(&[MODEL, FAST, REVIEW_MODEL]);
    config.limits.peer_messaging = peer_messaging;
    let h = Harness::with_config(config).await;
    let catalog = [
        (MODEL, Tier::Strong),
        (FAST, Tier::Fast),
        (REVIEW_MODEL, Tier::Balanced),
    ];
    set_catalog(&h, &catalog).await;
    let plan = plan_of(&[("build", MODEL), ("build.workers", FAST)]);
    lead_of(&h, "adaptive", plan, ReviewLevel::Standard).await
}

/// The adaptive lead may start builders: it is sent its plan's workers, its
/// contract states its own model and tier beside them and, unless the
/// measurement switch is off, offers peer messaging with the team's rules.
#[tokio::test]
async fn an_adaptive_lead_is_offered_builders_and_peer_messaging_unless_switched_off() {
    let lead = adaptive_contract(true).await;
    let policy = lead.delegation_policy.clone().expect("a bounded lead");
    let fast = ModelChoice::pinned(FAST.parse().unwrap(), Effort::Medium);
    assert_eq!(policy.workers, [WorkerChoice::from_plan(&fast)]);
    let contract = &lead.instructions;
    let own = format!("- You run on `{MODEL}`, the strong tier, at medium effort");
    for said in [
        own.as_str(),
        "- Workers (every child but a reviewer)",
        "## Builders",
        "\"builders\": {\"started\"",
        "You may let builders talk to each other",
        "roster message with `send_message`",
        "  - Never block on a peer for long.",
        "reviewed by one persistent reviewer agent you delegate to",
    ] {
        assert!(contract.contains(said), "missing {said:?} in {contract}");
    }
    assert!(contract.find("- Workers (") < contract.find("## Builders"));
    let off = adaptive_contract(false).await;
    let objective = &off.objective;
    assert!(
        objective.contains("lead when shared context, integration or validation dominates"),
        "{objective}"
    );
    for gone in ["talk", "roster", "peer"] {
        assert!(
            !objective.contains(gone),
            "{gone:?} in the prompt: {objective}"
        );
    }
    let quiet = off.instructions;
    assert!(quiet.contains(&own), "{quiet}");
    assert!(
        quiet.contains("\"builders\": {\"started\""),
        "still recorded"
    );
    let record = "\"roster\": <true if you gave your builders each other's agent ids, else false>";
    assert!(
        contract.contains(record) && quiet.contains(record),
        "either arm reports what happened: {quiet}"
    );
    for gone in [
        "let builders talk",
        "roster message",
        "Never block on a peer",
        "list_peers",
        "sent them a roster",
        "sending each other",
    ] {
        assert!(!quiet.contains(gone), "{gone:?} offered when off: {quiet}");
    }
}

/// An adaptive lead the model policy leaves no permitted builder is told to
/// build alone and still records that it started none.
#[tokio::test]
async fn an_adaptive_lead_left_no_builder_still_records_none_started() {
    let h = Harness::with_config(allowing(&[MODEL])).await;
    set_catalog(&h, &[(MODEL, Tier::Strong)]).await;
    let plan = plan_of(&[("build", MODEL)]);
    let lead = lead_of(&h, "adaptive", plan, ReviewLevel::None).await;
    let policy = lead.delegation_policy.clone().expect("a bounded lead");
    assert!(policy.workers.is_empty(), "{policy:?}");
    let contract = &lead.instructions;
    let own = format!("- You run on `{MODEL}`, the strong tier, at medium effort.");
    for said in [
        own.as_str(),
        "## Builders",
        "permits no builder",
        "\"builders\": {\"started\": 0, \"roster\": false, \"peer_messages\": null}",
    ] {
        assert!(contract.contains(said), "missing {said:?} in {contract}");
    }
    assert!(!contract.contains("let builders talk"), "{contract}");
}

/// A `direct` agent is offered no builders, whether it delegates only the
/// reviewer it owes or its plan pins `implement.workers`: direct declares none.
#[tokio::test]
async fn a_direct_lead_is_offered_no_builders_even_with_pinned_workers() {
    for workers in [None, Some(FAST)] {
        let h = Harness::with_config(allowing(&[MODEL, FAST, REVIEW_MODEL])).await;
        let catalog = [
            (MODEL, Tier::Strong),
            (FAST, Tier::Fast),
            (REVIEW_MODEL, Tier::Balanced),
        ];
        set_catalog(&h, &catalog).await;
        let mut entries = vec![("implement", MODEL)];
        entries.extend(workers.map(|fast| ("implement.workers", fast)));
        let lead = lead_of(&h, "direct", plan_of(&entries), ReviewLevel::Standard).await;
        assert!(!lead.leaf, "it delegates its reviewer");
        let contract = &lead.instructions;
        assert!(contract.contains("## Delegation"), "{contract}");
        for gone in [
            "## Builders",
            "You run on `",
            "let builders talk",
            "\"builders\"",
        ] {
            assert!(
                !contract.contains(gone),
                "{gone:?} in direct's contract ({workers:?}): {contract}"
            );
        }
    }
}

/// Any lead left no worker reads the same neutral reviewer-only rules, which
/// tell a lead of another pipeline nothing about building a change.
#[tokio::test]
async fn a_lead_left_no_worker_reads_neutral_reviewer_only_rules() {
    let h = Harness::with_config(allowing(&[MODEL, REVIEW_MODEL])).await;
    set_catalog(&h, &[]).await;
    let plan = plan_of(&[("build", MODEL), ("build.review", REVIEW_MODEL)]);
    let (_, lead) = build_lead(&h, plan).await;
    let policy = lead.delegation_policy.clone().expect("a bounded lead");
    assert!(policy.workers.is_empty(), "{policy:?}");
    let contract = &lead.instructions;
    assert!(
        contract.contains("Do this stage's own work yourself, in this one context"),
        "{contract}"
    );
    assert!(!contract.contains("Build the whole change"), "{contract}");
    assert!(!contract.contains("integrate_workspace"), "{contract}");
    assert!(worker_line(&lead).contains("): none. Do the work yourself"));
}
