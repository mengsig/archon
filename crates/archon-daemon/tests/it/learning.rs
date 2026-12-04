use crate::{common, feedback_common};
use archon_core::model::{Effort, ModelChoice};
use archon_core::model_tier::{CatalogModel, ModelCatalog, Tier};
use archon_core::outcome::{Outcome, OutcomeResult, OutcomeStage};
use archon_core::plan_origin::{Authority, PlanSource};
use archon_core::protocol::{Reply, Request};
use archon_core::queue::QueueState;
use archon_core::run::{PipelineRun, RunState};
use common::{Harness, PIPELINE, plan};

async fn samples(h: &Harness, model: &str, cost: f64, count: usize) {
    samples_of(h, &common::choice(model, Effort::Low), cost, count).await;
}

/// `count` finished runs of the test pipeline whose `implement` ran `choice`.
async fn samples_of(h: &Harness, choice: &ModelChoice, cost: f64, count: usize) {
    for n in 0..count {
        let item = h.enqueue(&format!("{} {n}", choice.model)).await;
        let now = archon_core::now();
        let mut store = h.ctx.store.lock().await;
        store
            .transition_item(&item.id, QueueState::Dispatching, now)
            .unwrap();
        let mut run = PipelineRun {
            id: archon_core::id::PipelineRunId::new(),
            item: item.id.clone(),
            pipeline: PIPELINE.into(),
            shipped: false,
            aether_run: None,
            workspace: h.repo.clone(),
            team_root: None,
            branch: "archon/test".into(),
            state: RunState::Running {
                stage_id: "implement".into(),
                attempt: 1,
            },
            cost_usd: cost,
            started_at: now,
            finished_at: None,
        };
        store.insert_run(&run).unwrap();
        store
            .transition_item(
                &item.id,
                QueueState::Running {
                    run: run.id.clone(),
                },
                now,
            )
            .unwrap();
        run.finish(
            RunState::Succeeded {
                summary: "done".into(),
            },
            now,
        )
        .unwrap();
        store
            .finish_run(
                &run,
                QueueState::Succeeded {
                    run: run.id.clone(),
                    summary: "done".into(),
                },
                now,
            )
            .unwrap();
        store
            .record_outcome(&sample_outcome(&run, &item, choice, cost, now))
            .unwrap();
    }
}

fn sample_outcome(
    run: &PipelineRun,
    item: &archon_core::queue::QueueItem,
    choice: &ModelChoice,
    cost: f64,
    now: archon_core::Timestamp,
) -> Outcome {
    assert_eq!(run.item, item.id);
    assert!(run.state.is_terminal());
    Outcome {
        run: run.id.clone(),
        item: item.id.clone(),
        repo: item.repo.clone(),
        pipeline: PIPELINE.into(),
        diff: None,
        stages: vec![OutcomeStage {
            stage: "implement".into(),
            choice: choice.clone(),
            cost_usd: cost,
            wall_secs: 30,
            attempts: 1,
            passed: Some(true),
        }],
        review_rounds: 0,
        result: OutcomeResult::Succeeded,
        failure: None,
        failure_source: None,
        review_pr: None,
        corrections: Vec::new(),
        feedback: Vec::new(),
        context: None,
        merged: None,
        cost_usd: cost,
        cost_provisional: true,
        count_estimates: true,
        wall_secs: 30,
        finished_at: now,
    }
}

#[tokio::test]
async fn seeded_outcomes_fill_the_plan_and_why_retains_sample_sizes() {
    let h = Harness::new().await;
    samples(&h, "codex/expensive", 2.0, 5).await;
    samples(&h, "codex/cheap", 0.2, 5).await;
    let mut partial = plan();
    partial.0.remove("implement");
    let item = h.enqueue_with("learned default", partial).await.unwrap();
    assert_eq!(
        item.model_plan.0["implement"][0].model.to_string(),
        "codex/cheap"
    );
    let Reply::LessonsWhy(why) = h
        .cli(Request::LessonsWhy {
            item: item.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("why")
    };
    assert!(why.routing["implement"].contains("n=5"));
    assert!(why.routing["implement"].contains("repository evidence"));
    let explicit = h.enqueue("explicit choice").await;
    assert_eq!(*explicit.model_plan, plan());
}

fn routing_sample_catalog() -> ModelCatalog {
    ModelCatalog::new(
        [
            (common::MODEL, Tier::Balanced),
            (common::REVIEW_MODEL, Tier::Balanced),
            ("codex/cheap", Tier::Fast),
            ("codex/expensive", Tier::Strong),
            ("codex/unpriced", Tier::Strong),
        ]
        .into_iter()
        .map(|(model, tier)| CatalogModel {
            model: model.parse().unwrap(),
            tier: Some(tier),
            is_default: false,
        })
        .collect(),
    )
}

fn routing_manifest(h: &Harness, stage_settings: &str) -> String {
    let path = h
        .repo
        .join(format!(".archon/pipelines/{PIPELINE}/pipeline.toml"));
    std::fs::read_to_string(&path).unwrap().replace(
        "prompt = \"implement.md\"",
        &format!("prompt = \"implement.md\"\n{stage_settings}"),
    )
}

async fn routing_cohort(h: &Harness) -> PipelineRun {
    let fast = common::choice("codex/cheap", Effort::Low);
    let cheap_run = feedback_common::sample(h, &fast, 0.1).await;
    samples_of(h, &fast, 0.1, 4).await;
    for (model, effort, cost) in [
        ("codex/expensive", Effort::Low, 0.2),
        ("codex/expensive", Effort::Medium, 0.7),
        ("codex/expensive", Effort::High, 0.5),
        ("codex/unpriced", Effort::High, 0.0),
    ] {
        samples_of(h, &common::choice(model, effort), cost, 5).await;
    }
    let store = h.ctx.store.lock().await;
    for mut outcome in store.outcomes(None).unwrap() {
        let observation = &mut outcome.stages[0];
        if observation.choice.effort == Effort::Medium {
            observation.passed = Some(false);
            store.record_outcome(&outcome).unwrap();
        }
    }
    cheap_run
}

#[tokio::test]
async fn advisory_tier_and_effort_leave_learned_choices_eligible() {
    let h = Harness::new().await;
    h.set_catalog(routing_sample_catalog()).await;
    let pipeline = routing_manifest(&h, "tier = \"strong\"\neffort = \"high\"");
    h.add_pipeline(PIPELINE, &pipeline);
    routing_cohort(&h).await;
    let advisory = h
        .enqueue_with("only advice", Default::default())
        .await
        .unwrap();
    assert_eq!(
        advisory.model_plan.0["implement"],
        [common::choice("codex/cheap", Effort::Low)]
    );
    let why = h.ctx.store.lock().await.lesson_why(&advisory.id).unwrap();
    assert!(why.routing["implement"].contains("median $0.1000"));
}

#[tokio::test]
async fn learned_defaults_and_reports_apply_the_same_minima_and_caps() {
    let h = Harness::new().await;
    h.set_catalog(routing_sample_catalog()).await;
    let pipeline = routing_manifest(
        &h,
        "tier = \"strong\"\nmin_tier = \"strong\"\nmin_effort = \"high\"",
    );
    h.add_pipeline(PIPELINE, &pipeline);
    h.repo_config("[models]\nmax_effort = \"medium\"\n");
    let cheap_run = routing_cohort(&h).await;
    let required = h
        .enqueue_with("declared minima", Default::default())
        .await
        .unwrap();
    let expected = common::choice("codex/expensive", Effort::Medium);
    assert_eq!(
        required.model_plan.0["implement"].as_slice(),
        std::slice::from_ref(&expected)
    );
    let why = h.ctx.store.lock().await.lesson_why(&required.id).unwrap();
    assert!(why.routing["implement"].starts_with("codex/expensive medium:"));
    assert!(why.routing["implement"].contains("median $0.5000"));

    let correction = feedback_common::request(
        &cheap_run,
        "implement",
        archon_core::outcome::CorrectionCause::Quality,
    );
    let receipt = feedback_common::correct(&h, correction).await.unwrap();
    let selected = receipt.view.selected.unwrap();
    assert_eq!(selected.choice, expected);
    assert_eq!((selected.passed, selected.runs), (0, 5));
    assert_eq!(
        receipt.view.corrected.unwrap().choice.model.to_string(),
        "codex/cheap"
    );

    let baseline = archon_core::model::ModelPlan(std::collections::BTreeMap::from([(
        "implement".into(),
        vec![expected.clone()],
    )]));
    h.ctx
        .store
        .lock()
        .await
        .record_static_plan(required.repo.as_ref(), PIPELINE, &baseline)
        .unwrap();
    let stats = routing_stats(&h).await;
    let selected = stats
        .routes
        .iter()
        .find(|row| row.stage == "implement")
        .unwrap();
    assert_eq!(selected.choice, expected);
    assert_eq!((selected.passed, selected.runs), (0, 5));
    assert_eq!(stats.pipelines[0].estimated_saving_usd, Some(0.0));
    assert_explicit_routing_override(&h).await;
}

async fn assert_explicit_routing_override(h: &Harness) {
    let mut explicit = plan();
    explicit.0.insert(
        "implement".into(),
        vec![common::choice("codex/cheap", Effort::Low)],
    );
    let pinned = h
        .enqueue_with("explicit overrides", explicit.clone())
        .await
        .unwrap();
    assert_eq!(*pinned.model_plan, explicit);
    let why = h.ctx.store.lock().await.lesson_why(&pinned.id).unwrap();
    assert!(!why.routing.contains_key("implement"));
}

async fn routing_stats(h: &Harness) -> archon_core::lesson::LessonStats {
    let Reply::LessonStats(stats) = h.cli(Request::LessonStats { repo: None }).await.unwrap()
    else {
        panic!("stats");
    };
    *stats
}

#[tokio::test]
async fn stats_keep_history_when_pipeline_requires_explicit_autonomy() {
    let h = Harness::with_config(crate::design_gate::live_config()).await;
    samples(&h, "codex/cheap", 0.1, 5).await;
    let before = routing_stats(&h).await;
    assert!(before.routes.iter().any(|route| route.stage == "implement"));
    let pipeline = routing_manifest(&h, "").replacen(
        "[[stage]]",
        "[[stage]]\nid = \"design\"\nkind = \"design\"\nprompt = \"implement.md\"\n\n[[stage]]",
        1,
    );
    h.add_pipeline(PIPELINE, &pipeline);
    let accepted = crate::design_gate::enqueue(&h, crate::design_gate::live(), None)
        .await
        .unwrap();
    assert!(accepted.model_plan.0.contains_key("design"));
    let after = routing_stats(&h).await;
    assert_eq!(after.outcomes, before.outcomes);
    assert_eq!(after.pipelines.len(), before.pipelines.len());
    assert!(after.routes.is_empty());
}

#[tokio::test]
async fn retry_without_a_replacement_plan_keeps_the_learned_explanation() {
    let h = Harness::new().await;
    samples(&h, "codex/cheap", 0.1, 5).await;
    let item = h
        .enqueue_with("learned choice", Default::default())
        .await
        .unwrap();
    let before = h.ctx.store.lock().await.lesson_why(&item.id).unwrap();
    assert!(before.routing["implement"].starts_with("codex/cheap low:"));
    crate::effort_sizing::cancel(&h, &item.id).await;
    let retried = crate::effort_sizing::retry(&h, &item.id).await.unwrap();
    assert_eq!(
        retried.model_plan.0["implement"],
        item.model_plan.0["implement"]
    );
    let after = h.ctx.store.lock().await.lesson_why(&item.id).unwrap();
    assert_eq!(after.routing, before.routing);
}

#[tokio::test]
async fn retry_replaces_a_learned_choice_below_new_minima() {
    let h = Harness::new().await;
    h.set_catalog(routing_sample_catalog()).await;
    routing_cohort(&h).await;
    let item = h
        .enqueue_with(
            "retry after raising minima",
            feedback_common::without_implement(),
        )
        .await
        .unwrap();
    assert_eq!(
        item.model_plan.0["implement"],
        [common::choice("codex/cheap", Effort::Low)]
    );
    let pipeline = routing_manifest(&h, "min_tier = \"strong\"\nmin_effort = \"high\"");
    h.add_pipeline(PIPELINE, &pipeline);
    crate::effort_sizing::cancel(&h, &item.id).await;
    let retried = crate::effort_sizing::retry(&h, &item.id).await.unwrap();
    assert_eq!(
        retried.model_plan.0["implement"],
        [common::choice("codex/expensive", Effort::High)]
    );
    assert_eq!(retried.model_plan.0["review"], item.model_plan.0["review"]);
    let why = h.ctx.store.lock().await.lesson_why(&item.id).unwrap();
    assert!(why.routing["implement"].starts_with("codex/expensive high:"));
    assert!(why.routing["implement"].contains("n=5"));
    assert!(!why.routing.contains_key("review"));
}

#[tokio::test]
async fn rejected_update_keeps_the_active_route_explanation() {
    let h = Harness::new().await;
    samples(&h, "codex/cheap", 0.1, 5).await;
    let item = h
        .enqueue_with(
            "active learned choice",
            feedback_common::without_implement(),
        )
        .await
        .unwrap();
    let before = h.ctx.store.lock().await.lesson_why(&item.id).unwrap();
    assert!(before.routing["implement"].starts_with("codex/cheap low:"));
    let error = h
        .cli(Request::UpdateItem {
            item: item.id.clone(),
            patch: archon_core::protocol::ItemPatch {
                model_plan: Some(plan().into()),
                stage_timeouts: [("absent".into(), 1)].into(),
                ..Default::default()
            },
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("stage_timeouts names stage"));
    let store = h.ctx.store.lock().await;
    assert_eq!(store.item(&item.id).unwrap().model_plan, item.model_plan);
    assert_eq!(store.lesson_why(&item.id).unwrap().routing, before.routing);
}

#[tokio::test]
async fn retry_checks_the_learned_tier_floor_after_catalog_recovers() {
    let h = Harness::new().await;
    h.set_catalog(routing_sample_catalog()).await;
    routing_cohort(&h).await;
    let (item, model, _) = feedback_common::default_route(&h).await;
    assert_eq!(model, "codex/cheap");
    let pipeline = routing_manifest(&h, "min_tier = \"strong\"");
    h.add_pipeline(PIPELINE, &pipeline);
    crate::effort_sizing::cancel(&h, &item.id).await;
    let unavailable =
        || archon_aether::fake::Scripted::refuse("internal", "catalog temporarily unavailable");
    for _ in 0..2 {
        h.catalog_server.script("list_models", unavailable());
    }
    let error = crate::effort_sizing::retry(&h, &item.id).await.unwrap_err();
    assert!(error.to_string().contains("minimum tier strong"));
    assert_eq!(h.item(&item.id).await.model_plan, item.model_plan);

    h.catalog_server.script("list_models", unavailable());
    let retried = crate::effort_sizing::retry(&h, &item.id).await.unwrap();
    assert_eq!(
        retried.model_plan.0["implement"],
        [common::choice("codex/expensive", Effort::Low)]
    );
    let why = h.ctx.store.lock().await.lesson_why(&item.id).unwrap();
    assert!(why.routing["implement"].starts_with("codex/expensive low:"));
}

#[tokio::test]
async fn learned_default_respects_repository_policy_and_disabled_config() {
    let h = Harness::new().await;
    samples(&h, "codex/expensive", 2.0, 5).await;
    samples(&h, "codex/cheap", 0.2, 5).await;
    h.repo_config("[models]\ndeny = [\"codex/cheap\"]\n");
    let mut partial = plan();
    partial.0.remove("implement");
    let item = h
        .enqueue_with("permitted learned default", partial.clone())
        .await
        .unwrap();
    assert_eq!(
        item.model_plan.0["implement"][0].model.to_string(),
        "codex/expensive"
    );
    let mut config = archon_core::config::Config::default();
    config.learning.enabled = false;
    let disabled = Harness::with_config(config).await;
    samples(&disabled, "codex/cheap", 0.2, 5).await;
    assert!(
        disabled
            .ctx
            .store
            .lock()
            .await
            .outcomes(None)
            .unwrap()
            .is_empty()
    );
    let item = disabled.enqueue_with("disabled", partial).await.unwrap();
    let own = &disabled.ctx.config.orchestrator.model;
    assert_eq!(&item.model_plan.0["implement"][0].model, own, "the default");
}

/// An enqueue naming no model takes the default, which is the baseline: then
/// evidence picks a stage's model, and the saving is measured against it.
#[tokio::test]
async fn an_enqueue_naming_no_model_takes_the_default_until_evidence_picks_one() {
    let h = Harness::new().await;
    let own = h.ctx.config.orchestrator.model.clone();
    let unnamed = archon_core::model::ModelPlan::default;
    let plain = h.enqueue_with("nothing learned", unnamed()).await.unwrap();
    assert_eq!(plain.model_plan.0.len(), 3, "{:?}", plain.model_plan);
    let default = plain.model_plan.0["implement"][0].clone();
    for choices in plain.model_plan.0.values() {
        assert_eq!(
            choices,
            std::slice::from_ref(&default),
            "one default for every stage"
        );
    }
    assert_eq!(default.model, own);

    samples_of(&h, &default, 2.0, 5).await;
    samples(&h, "codex/cheap", 0.2, 5).await;
    let learned = h.enqueue_with("learned", unnamed()).await.unwrap();
    let implement = &learned.model_plan.0["implement"][0];
    assert_eq!(implement.model.to_string(), "codex/cheap");
    let review = &learned.model_plan.0["review"];
    assert_eq!(review, std::slice::from_ref(&default), "no evidence");
    let Reply::LessonStats(stats) = h.cli(Request::LessonStats { repo: None }).await.unwrap()
    else {
        panic!("stats");
    };
    assert_eq!(stats.pipelines[0].estimated_saving_usd, Some(1.8));
}

#[tokio::test]
async fn distillation_queues_once_per_window_and_never_learns_from_itself() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 5;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/cheap", 0.2, 5).await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
    let errands: Vec<_> = items.iter().filter(|i| i.pipeline == "errand").collect();
    assert_eq!(errands.len(), 1);
    assert_eq!(errands[0].budget_usd, Some(1.0));
    for entries in crate::plan_origins::shown(&h, errands[0]).await.values() {
        for origin in entries {
            assert_eq!(origin.model.by, Authority::Daemon, "{origin:?}");
            assert_eq!(origin.model.source, PlanSource::Fallback, "{origin:?}");
        }
    }
    assert_eq!(crate::plan_origins::unattributed(&h).await, 0);
    h.dispatch().await;
    h.settle_running(|_| archon_core::run::StageOutcome::Completed {
        summary: "Distilled".into(),
        structured: Some(
            serde_json::json!({"lessons":[{"kind":"practice","text":"Run migration checks."}]}),
        ),
    })
    .await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let store = h.ctx.store.lock().await;
    assert_eq!(store.outcomes(None).unwrap().len(), 5);
    let lessons = store.lessons(&Default::default()).unwrap();
    assert_eq!(lessons.len(), 1);
    assert_eq!(lessons[0].state, archon_core::lesson::LessonState::Proposed);
    assert_eq!(
        store
            .items(&Default::default())
            .unwrap()
            .iter()
            .filter(|i| i.pipeline == "errand")
            .count(),
        1
    );
}

#[tokio::test]
async fn distillation_plans_only_a_model_aether_lists() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 4;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/gpt-6.1-astra", 0.0, 2).await;
    samples(&h, "codex/listed", 0.3, 2).await;
    let listed = vec!["codex/listed".parse().unwrap()];
    h.set_learning_models(listed).await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
    let errands: Vec<_> = items.iter().filter(|i| i.pipeline == "errand").collect();
    assert_eq!(errands.len(), 1, "one window, one errand");
    let planned: Vec<_> = errands[0].model_plan.0.values().flatten().collect();
    assert!(!planned.is_empty());
    assert!(
        planned
            .iter()
            .all(|c| c.model.to_string() == "codex/listed"),
        "the cheaper unlisted id is never planned: {planned:?}"
    );
}

fn errand_models(items: &[archon_core::queue::QueueItem]) -> Vec<String> {
    let errands = items.iter().filter(|i| i.pipeline == "errand");
    let plans = errands.flat_map(|i| i.model_plan.0.values().flatten());
    plans.map(|c| c.model.to_string()).collect()
}

#[tokio::test]
async fn distillation_falls_back_to_a_listed_model_when_no_stage_ran_on_one() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 2;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/gpt-6.1-astra", 0.0, 2).await;
    let own = h.ctx.config.orchestrator.model.to_string();
    assert_ne!(
        own, "codex/listed",
        "the orchestrator's model is not listed"
    );
    let listed = vec!["codex/listed".parse().unwrap()];
    h.set_learning_models(listed).await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
    assert_eq!(errand_models(&items), ["codex/listed"]);
}

#[tokio::test]
async fn distillation_queues_nothing_when_no_listed_model_is_permitted() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 2;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/gpt-6.1-astra", 0.0, 2).await;
    let listed = vec!["codex/denied".parse().unwrap()];
    h.set_learning_models(listed).await;
    h.repo_config("[models]\ndeny = [\"codex/denied\"]\n");
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
    assert!(
        errand_models(&items).is_empty(),
        "{:?}",
        errand_models(&items)
    );
    assert_eq!(items.len(), 2, "only the sampled items exist");
}

#[tokio::test]
async fn distillation_reads_a_window_whose_older_items_retention_deleted() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 2;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/cheap", 0.2, 1).await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let later = archon_core::now() + chrono::Duration::days(1);
    let pruned = h
        .ctx
        .store
        .lock()
        .await
        .prune_history(later, 10, |_, _| false)
        .unwrap();
    assert_eq!(pruned.items, 1, "{pruned:?}");

    samples(&h, "codex/cheap", 0.2, 1).await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let store = h.ctx.store.lock().await;
    assert_eq!(store.outcomes(None).unwrap().len(), 2, "learning stays");
    let items = store.items(&Default::default()).unwrap();
    let errands = items.iter().filter(|i| i.pipeline == "errand").count();
    assert_eq!(
        errands, 1,
        "the window is distilled without the deleted item"
    );
}

#[tokio::test]
async fn orchestrator_advice_is_frozen_per_generation_and_includes_repository_lessons() {
    let h = Harness::new().await;
    let Reply::Lesson(lesson) = h
        .cli(Request::RecordLesson(archon_core::lesson::LessonDraft {
            kind: archon_core::lesson::LessonKind::Practice,
            text: "Use the repo check command.".into(),
            repo: Some(archon_core::protocol::RepoRef(common::REPO_NAME.into())),
            pipeline: None,
            item: None,
        }))
        .await
        .unwrap()
    else {
        panic!("lesson");
    };
    let first =
        archon_daemon::learned::lessons_for_orchestrator(&*h.ctx.store.lock().await).unwrap();
    assert!(first.contains("Use the repo check command."));
    h.cli(Request::UpdateLesson {
        lesson: lesson.id,
        patch: archon_core::lesson::LessonPatch {
            text: Some("Use the new repo check command.".into()),
            ..Default::default()
        },
    })
    .await
    .unwrap();
    let mut store = h.ctx.store.lock().await;
    assert_eq!(
        archon_daemon::learned::lessons_for_orchestrator(&store).unwrap(),
        first
    );
    store
        .kv_set(archon_queue::store::keys::ORCHESTRATOR_GENERATION, "next")
        .unwrap();
    assert!(
        archon_daemon::learned::lessons_for_orchestrator(&store)
            .unwrap()
            .contains("new repo")
    );
}

#[tokio::test]
async fn escaped_lesson_text_fits_the_rendered_contract_and_orchestrator_limits() {
    use archon_core::lesson::{LessonDraft, LessonKind};
    let h = Harness::new().await;
    for n in 0..10 {
        h.cli(Request::RecordLesson(LessonDraft {
            kind: LessonKind::Practice,
            text: format!("Observation {n} {}.", "a".repeat(270)),
            repo: None,
            pipeline: None,
            item: None,
        }))
        .await
        .unwrap();
    }
    let store = h.ctx.store.lock().await;
    let advice = archon_daemon::learned::lessons_for_orchestrator(&store).unwrap();
    assert!(!advice.is_empty() && advice.len() <= 4096);
    let lessons = store.select_lessons(None, Some(PIPELINE), 6, 1200).unwrap();
    assert!(!lessons.is_empty());
    let contract = archon_pipeline::contract::lesson_rules(&lessons).unwrap();
    assert!(contract.len() <= 1200);
    assert!(contract.contains("never widen permissions"));
}

#[tokio::test]
async fn savings_require_a_measured_static_baseline() {
    let h = Harness::new().await;
    samples(&h, "codex/expensive", 2.0, 5).await;
    samples(&h, "codex/cheap", 0.2, 5).await;
    assert_eq!(
        routing_stats(&h).await.pipelines[0].estimated_saving_usd,
        None
    );
    let baseline = archon_core::model::ModelPlan(std::collections::BTreeMap::from([(
        "implement".into(),
        vec![common::choice("codex/expensive", Effort::Low)],
    )]));
    {
        let store = h.ctx.store.lock().await;
        let repo = store
            .repo(&archon_core::protocol::RepoRef(common::REPO_NAME.into()))
            .unwrap();
        store
            .record_static_plan(Some(&repo.id), PIPELINE, &baseline)
            .unwrap();
    }
    assert_eq!(
        routing_stats(&h).await.pipelines[0].estimated_saving_usd,
        Some(1.8)
    );
}

#[tokio::test]
async fn a_known_diff_size_never_pools_evidence_from_another_size() {
    let h = Harness::new().await;
    samples(&h, "codex/large", 2.0, 5).await;
    samples(&h, "codex/small", 0.2, 5).await;
    {
        let store = h.ctx.store.lock().await;
        for mut outcome in store.outcomes(None).unwrap() {
            let added = if outcome.stages[0].choice.model.model == "large" {
                500
            } else {
                10
            };
            outcome.diff = Some(archon_core::outcome::DiffStat {
                files: 1,
                added,
                deleted: 0,
            });
            store.record_outcome(&outcome).unwrap();
        }
    }
    let mut partial = plan();
    partial.0.remove("implement");
    let request = |size: &str| {
        Request::Enqueue(archon_core::protocol::EnqueueRequest {
            request_excerpt: None,
            intent: None,
            onto: None,
            stage_timeouts: Default::default(),
            deadline: None,
            repo: Some(archon_core::protocol::RepoRef(common::REPO_NAME.into())),
            pipeline: Some(PIPELINE.into()),
            title: format!("size {size}"),
            brief: "Sized task".into(),
            priority: Default::default(),
            depends_on: vec![],
            tags: vec![format!("diff:{size}")],
            model_plan: partial.clone().into(),
            model_reasons: None,
            budget_usd: None,
            idempotency_key: None,
            autonomy: Default::default(),
            origin: None,
        })
    };
    let Reply::Item(item) = h.cli(request("large")).await.unwrap() else {
        panic!("item");
    };
    assert_eq!(
        item.model_plan.0["implement"][0].model.to_string(),
        "codex/large"
    );
    let Reply::Item(medium) = h.cli(request("medium")).await.unwrap() else {
        panic!("item");
    };
    assert_eq!(
        medium.model_plan.0["implement"][0].model, h.ctx.config.orchestrator.model,
        "a bucket with no evidence takes the default, not another size's choice"
    );
}

#[tokio::test]
async fn distillation_null_proposal_is_no_proposal() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 1;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/cheap", 0.2, 1).await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    h.dispatch().await;
    h.settle_running(|_| archon_core::run::StageOutcome::Completed {
        summary: "Distilled".into(),
        structured: Some(serde_json::json!({"lessons":[{"kind":"practice","text":"Migration checks catch schema drift."}],"pipeline_proposal":null})),
    }).await;
    let store = h.ctx.store.lock().await;
    let errands = store.items(&Default::default()).unwrap();
    let errand = errands.iter().find(|i| i.pipeline == "errand").unwrap();
    let run = store.runs_for_item(&errand.id).unwrap().pop().unwrap();
    assert_eq!(
        store
            .kv_get(&format!("learning/applied/{}", run.id))
            .unwrap()
            .as_deref(),
        Some("1")
    );
    assert_eq!(store.lessons(&Default::default()).unwrap().len(), 1);
}

#[tokio::test]
async fn rejected_distillation_never_partially_records_lessons() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 1;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/cheap", 0.2, 1).await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    h.dispatch().await;
    h.settle_running(|_| archon_core::run::StageOutcome::Completed {
        summary: "Distilled".into(),
        structured: Some(serde_json::json!({"lessons":[{"kind":"practice","text":"Migration checks catch schema drift."}],"pipeline_proposal":{"name":"../escape","files":{}}})),
    }).await;
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .lessons(&Default::default())
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn distillation_has_only_one_in_flight_per_repository() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 1;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/cheap", 0.2, 4).await;
    for _ in 0..4 {
        archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    }
    let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
    assert_eq!(items.iter().filter(|i| i.pipeline == "errand").count(), 1);
}

#[tokio::test]
async fn cold_start_explores_ready_models_within_policy_and_keeps_explanations() {
    let h = Harness::with_config(Default::default()).await;
    let own = h.ctx.config.orchestrator.model.clone();
    h.set_learning_models(vec![
        own.clone(),
        "codex/unseen".parse().unwrap(),
        "codex/denied".parse().unwrap(),
    ])
    .await;
    h.repo_config("[models]\ndeny = [\"codex/denied\"]\n");
    let mut unseen = 0;
    for n in 0..200 {
        let item = h
            .enqueue_with(&format!("cold {n}"), Default::default())
            .await
            .unwrap();
        let chosen = &item.model_plan.0["implement"][0];
        assert_ne!(chosen.model.to_string(), "codex/denied");
        if chosen.model.to_string() == "codex/unseen" {
            unseen += 1;
            let why = h.ctx.store.lock().await.lesson_why(&item.id).unwrap();
            assert!(why.routing["implement"].contains("Wilson"));
            assert!(why.routing["implement"].contains("revision="));
        }
    }
    assert!(
        (1..=40).contains(&unseen),
        "{unseen} cold-start explorations"
    );
}

#[tokio::test]
async fn orchestrator_lessons_require_an_item_and_start_scoped_and_proposed() {
    use archon_core::lesson::{LessonDraft, LessonKind, LessonState};
    let h = Harness::new().await;
    let mut draft = LessonDraft {
        kind: LessonKind::Practice,
        text: "Migration checks catch schema drift.".into(),
        repo: None,
        pipeline: None,
        item: None,
    };
    assert!(
        h.orchestrator(Request::RecordLesson(draft.clone()))
            .await
            .is_err()
    );
    let item = h.enqueue("lesson source").await;
    draft.item = Some(item.id.clone());
    let Reply::Lesson(lesson) = h.orchestrator(Request::RecordLesson(draft)).await.unwrap() else {
        panic!("lesson");
    };
    assert_eq!(lesson.scope.repo, item.repo);
    assert_eq!(lesson.state, LessonState::Proposed);
    assert!(lesson.confidence <= 0.15);
    let selected = h
        .ctx
        .store
        .lock()
        .await
        .select_lessons(item.repo.as_ref(), Some(PIPELINE), 6, 1200)
        .unwrap();
    assert_eq!(selected.len(), 1);
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .select_lessons(None, Some(PIPELINE), 6, 1200)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_capture_error_after_commit_does_not_abort_cancellation_or_agent_cleanup() {
    let h = Harness::new().await;
    let item = h.enqueue("finish despite learning").await;
    h.dispatch().await;
    let stage = h.running().await.pop().unwrap();
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&format!("run_vars:{}", stage.run), "malformed")
        .unwrap();
    h.cli(Request::CancelItem {
        item: item.id.clone(),
        reason: Some("stop".into()),
    })
    .await
    .unwrap();
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .item(&item.id)
            .unwrap()
            .state
            .is_terminal()
    );
    assert!(
        h.backend
            .cancelled()
            .contains(stage.aether_agent.as_ref().unwrap())
    );
    let notices = h
        .notices(archon_core::notify::NotificationKind::Outcome)
        .await;
    assert_eq!(
        notices
            .iter()
            .filter(|n| n.contains("Learning could not"))
            .count(),
        1
    );
    assert!(notices.iter().any(|n| n.contains("Cancelled")));
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .outcome(&stage.run)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn distillation_reserves_a_global_daily_budget_and_disabling_cancels_queued_work() {
    let mut config = archon_core::config::Config::default();
    // This budget test mutates its context and does not exercise design sessions.
    config.design.enabled = false;
    config.learning.distill_every = 1;
    config.learning.distill_daily_budget_usd = 1.0;
    let mut h = Harness::with_config(config).await;
    samples(&h, "codex/cheap", 0.2, 3).await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    assert!(
        !h.ctx
            .store
            .lock()
            .await
            .distillation_available(&archon_core::id::RepoId::new(), Some(1.0))
            .unwrap()
    );
    std::sync::Arc::get_mut(&mut h.ctx)
        .unwrap()
        .config
        .learning
        .enabled = false;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
    let errands: Vec<_> = items.iter().filter(|i| i.pipeline == "errand").collect();
    assert_eq!(errands.len(), 1);
    assert!(matches!(errands[0].state, QueueState::Cancelled { .. }));
}

/// The daily reservation holds an errand back only while budgets are on.
#[tokio::test]
async fn distillation_reservation_is_lifted_when_budgets_are_off() {
    for (budgets_enabled, daily, queued) in [(true, 0.5, 0), (false, 0.5, 1), (false, 0.0, 0)] {
        let mut config = archon_core::config::Config::default();
        config.learning.distill_every = 1;
        config.learning.distill_daily_budget_usd = daily;
        config.limits.budgets_enabled = budgets_enabled;
        let h = Harness::with_config(config).await;
        samples(&h, "codex/cheap", 0.2, 3).await;
        archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
        let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
        let errands = items.iter().filter(|i| i.pipeline == "errand").count();
        assert_eq!(errands, queued, "enabled {budgets_enabled}, daily {daily}");
    }
}

#[tokio::test]
async fn imported_history_never_queues_paid_distillation() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 1;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/cheap", 0.2, 5).await;
    let store = h.ctx.store.lock().await;
    for outcome in store.outcomes(None).unwrap() {
        store
            .save_learning_value(&format!("learning/imported/{}", outcome.run), "1")
            .unwrap();
    }
    drop(store);
    for _ in 0..3 {
        archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    }
    let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
    assert!(!items.iter().any(|i| i.pipeline == "errand"));
}

#[tokio::test]
async fn ordinary_operator_chat_is_not_a_correction_but_structured_feedback_is() {
    let h = Harness::new().await;
    let item = h.enqueue("operator feedback").await;
    h.dispatch().await;
    let stage = h.running().await.pop().unwrap();
    h.ctx.aether.replace(None).unwrap();
    let sent = h
        .cli(Request::Say {
            command_id: None,
            text: "Actually add another test for the typo".into(),
            images: Vec::new(),
        })
        .await;
    assert!(matches!(
        sent,
        Err(archon_core::ArchonError::Unavailable(_))
    ));
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .kv_get(&format!("learning/corrections/{}", stage.run))
            .unwrap()
            .is_none()
    );
    let event = serde_json::json!({"item":item.id,"stage":stage.stage_id,"cause":"quality","reason":"The result regresses parsing"});
    let sent = h
        .cli(Request::Say {
            command_id: None,
            text: format!("correction {event}"),
            images: Vec::new(),
        })
        .await;
    assert!(matches!(
        sent,
        Err(archon_core::ArchonError::Unavailable(_))
    ));
    let feedback = h
        .ctx
        .store
        .lock()
        .await
        .kv_get(&format!("learning/feedback/{}", stage.run))
        .unwrap()
        .unwrap();
    let events: Vec<archon_core::outcome::CorrectionEvent> =
        serde_json::from_str(&feedback).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].item, item.id);
    assert_eq!(events[0].stage, stage.stage_id);
}

#[tokio::test]
async fn stats_survive_the_removal_of_a_repository_with_runs() {
    let h = Harness::new().await;
    samples(&h, "codex/cheap", 0.2, 2).await;
    {
        let mut store = h.ctx.store.lock().await;
        let repo = store.repos().unwrap().remove(0);
        store.remove_repo(&repo.id).unwrap();
    }
    let Reply::LessonStats(stats) = h.cli(Request::LessonStats { repo: None }).await.unwrap()
    else {
        panic!("stats");
    };
    assert_eq!(stats.outcomes, 2);
    assert_eq!(stats.pipelines.len(), 1);
    assert!(stats.repo_names.is_empty(), "the repository is gone");
    assert_eq!(stats.pipelines[0].estimated_saving_usd, None);
}

#[tokio::test]
async fn distillation_rechecks_a_saved_draft_and_waits_for_a_listed_model() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 2;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/cheap", 0.1, 2).await;
    let draft = h.enqueue("obsolete distillation draft").await;
    let repo = draft.repo.as_ref().unwrap();
    let draft_key = format!("learning/distill-draft/{repo}/0");
    let cursor_key = format!("learning/distilled-v2/{repo}");
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&draft_key, &serde_json::to_string(&draft).unwrap())
        .unwrap();
    h.set_learning_models(Vec::new()).await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .kv_get(&cursor_key)
            .unwrap()
            .is_none()
    );
    h.set_learning_models(vec!["codex/listed".parse().unwrap()])
        .await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
    assert_eq!(errand_models(&items), ["codex/listed"]);
}

/// An errand whose insert committed before its cursor did is kept, not drafted
/// again: a model that left the catalog since cannot strand the cursor.
#[tokio::test]
async fn a_committed_distillation_is_kept_after_its_model_left_the_catalog() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 2;
    config.learning.distill_daily_budget_usd = 10.0;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/cheap", 0.1, 2).await;
    h.set_learning_models(vec!["codex/listed".parse().unwrap()])
        .await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let items = h.ctx.store.lock().await.items(&Default::default()).unwrap();
    assert_eq!(errand_models(&items), ["codex/listed"]);
    let errand = items.iter().find(|i| i.pipeline == "errand").unwrap();
    let repo = errand.repo.as_ref().unwrap();
    let cursor_key = format!("learning/distilled-v2/{repo}");
    {
        // The daemon stopped between the insert and its cursor; the errand ended.
        let mut store = h.ctx.store.lock().await;
        assert_eq!(store.kv_get(&cursor_key).unwrap().as_deref(), Some("2"));
        store.kv_set(&cursor_key, "0").unwrap();
        let cancelled = QueueState::Cancelled { reason: None };
        store
            .transition_item(&errand.id, cancelled, archon_core::now())
            .unwrap();
    }
    h.set_learning_models(vec!["codex/next".parse().unwrap()])
        .await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let store = h.ctx.store.lock().await;
    assert_eq!(store.kv_get(&cursor_key).unwrap().as_deref(), Some("2"));
    let items = store.items(&Default::default()).unwrap();
    assert_eq!(errand_models(&items), ["codex/listed"], "no second errand");
}

/// Another item may hold the key the next errand is inserted under: it is not
/// taken for the errand, and the cursor waits behind the key's conflict.
#[tokio::test]
async fn an_unrelated_item_under_an_errands_key_is_not_taken_for_the_errand() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 2;
    config.learning.distill_daily_budget_usd = 10.0;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/cheap", 0.1, 2).await;
    let repo = h.ctx.store.lock().await.repos().unwrap()[0].id.clone();
    let mut request = common::enqueue_request(common::REPO_NAME, PIPELINE, "unrelated", plan());
    request.idempotency_key = Some(format!("learning:{repo}:0"));
    let Reply::Item(unrelated) = h.cli(Request::Enqueue(request)).await.unwrap() else {
        panic!("an enqueue replies with its item");
    };
    assert_eq!(unrelated.budget_usd, None, "no errand's budget");
    h.set_learning_models(vec!["codex/listed".parse().unwrap()])
        .await;
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let store = h.ctx.store.lock().await;
    let cursor = store.kv_get(&format!("learning/distilled-v2/{repo}"));
    assert_eq!(cursor.unwrap(), None, "the cursor did not move");
    let tagged = store.kv_get(&format!("learning/distillation/{}", unrelated.id));
    assert_eq!(tagged.unwrap(), None, "not marked as a distillation");
    let items = store.items(&Default::default()).unwrap();
    assert!(errand_models(&items).is_empty(), "no errand was inserted");
}

/// An item that replays the draft's own request under the errand's key is
/// taken for it as before, whatever budget it has since been given.
#[tokio::test]
async fn a_replay_of_the_drafts_request_is_the_errand_whatever_its_budget() {
    let mut config = archon_core::config::Config::default();
    config.learning.distill_every = 2;
    config.learning.distill_daily_budget_usd = 10.0;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/cheap", 0.1, 2).await;
    let mut draft = h.enqueue("the draft's request").await;
    draft.id = archon_core::id::QueueItemId::new();
    draft.budget_usd = Some(1.0);
    let asked = draft.model_plan.plan().clone();
    draft.model_plan = archon_core::plan_origin::PlannedPlan::legacy(asked);
    let mut twin = draft.clone();
    twin.id = archon_core::id::QueueItemId::new();
    let repo = draft.repo.clone().expect("the test repository");
    {
        let mut store = h.ctx.store.lock().await;
        let key = format!("learning:{repo}:0");
        store.insert_item(&twin, Some(&key)).unwrap();
        twin.budget_usd = Some(2.0);
        store.update_item(&twin).unwrap();
        let saved = serde_json::to_string(&draft).unwrap();
        let draft_key = format!("learning/distill-draft/{repo}/0");
        store.save_learning_value(&draft_key, &saved).unwrap();
    }
    archon_daemon::learned::maintenance(&h.ctx).await.unwrap();
    let store = h.ctx.store.lock().await;
    let cursor = store.kv_get(&format!("learning/distilled-v2/{repo}"));
    assert_eq!(cursor.unwrap().as_deref(), Some("2"), "the window is used");
    let tagged = store.kv_get(&format!("learning/distillation/{}", twin.id));
    assert_eq!(tagged.unwrap().as_deref(), Some(repo.as_str()));
    assert!(store.item(&draft.id).is_err(), "the draft was not inserted");
}

#[tokio::test]
async fn a_learned_model_removed_from_the_catalog_cannot_be_chosen_again() {
    let mut config = archon_core::config::Config::default();
    config.learning.explore_rate = 0.0;
    let h = Harness::with_config(config).await;
    samples(&h, "codex/cheap", 0.2, 5).await;
    let learned = h
        .enqueue_with("before removal", Default::default())
        .await
        .unwrap();
    assert_eq!(
        learned.model_plan.0["implement"][0].model.to_string(),
        "codex/cheap"
    );
    h.set_learning_models(vec![h.ctx.config.orchestrator.model.clone()])
        .await;
    let replaced = h
        .enqueue_with("after removal", Default::default())
        .await
        .unwrap();
    assert_eq!(
        replaced.model_plan.0["implement"][0].model,
        h.ctx.config.orchestrator.model
    );
}
