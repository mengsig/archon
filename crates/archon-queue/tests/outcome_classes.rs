//! A failed run's class comes from its stage records, never its error's words.
mod common;
use archon_core::catalog::StageKind;
use archon_core::cost::STAGE_BUDGET_UNENFORCEABLE;
use archon_core::error::ArchonError;
use archon_core::outcome::{ClassSource, FailureClass, Outcome};
use archon_core::queue::QueueState;
use archon_core::run::{
    BUDGET_STAGE, PipelineRun, RunState, StageOutcome, StageRun, StageState, Verdict,
    refused_at_spawn, review_tally_key,
};
use archon_queue::Store;
use common::*;

/// The words 1.6.3 read a class from, in one error.
const MISLEADING: &str = "stage `review` failed: aether reported a timeout near the budget";

/// Fails a fresh run under `stage_id` after `stages` settled, and captures it.
fn failed_with(
    stage_id: &str,
    error: &str,
    stages: impl Fn(&PipelineRun) -> Vec<StageRun>,
) -> Outcome {
    failed_in(&item(None, "classed").pipeline, stage_id, error, stages)
}

/// The outcome of a run of `pipeline` that failed under `stage_id`.
fn failed_in(
    pipeline: &str,
    stage_id: &str,
    error: &str,
    stages: impl Fn(&PipelineRun) -> Vec<StageRun>,
) -> Outcome {
    captured(pipeline, stage_id, error, stages, false)
}

/// Like [`failed_in`]; `tallied` keeps, for each stage, the review tally
/// archond writes when one of its reviewers fails the work.
fn captured(
    pipeline: &str,
    stage_id: &str,
    error: &str,
    stages: impl Fn(&PipelineRun) -> Vec<StageRun>,
    tallied: bool,
) -> Outcome {
    let mut store = store();
    let mut classed = item(None, "classed");
    classed.pipeline = pipeline.into();
    let item = store.insert_item(&classed, None).unwrap();
    let run = start(&mut store, &item.id);
    let fail_tally = serde_json::json!({
        "fails": [{"agent": "agt_01JB000000000000000000000R", "head": "abc1234", "findings": ["a bug"]}],
        "read": ["agt_01JB000000000000000000000R"],
    });
    for stage in stages(&run) {
        store.upsert_stage_run(&stage).unwrap();
        if tallied {
            let key = review_tally_key(&stage.id);
            store.kv_set(&key, &fail_tally.to_string()).unwrap();
        }
    }
    fail(&mut store, &run, stage_id, error);
    store
        .capture_outcome(&store.run(&run.id).unwrap(), None, true)
        .unwrap();
    store.outcome(&run.id).unwrap().unwrap()
}

fn fail(store: &mut Store, run: &PipelineRun, stage_id: &str, error: &str) {
    let state = RunState::Failed {
        stage_id: stage_id.into(),
        error: error.into(),
    };
    let finished = PipelineRun {
        state,
        finished_at: Some(t(50)),
        ..run.clone()
    };
    let next = QueueState::Failed {
        run: Some(run.id.clone()),
        error: error.into(),
    };
    store.finish_run(&finished, next, t(50)).unwrap();
}

fn settled(run: &PipelineRun, stage_id: &str, kind: StageKind, state: StageState) -> StageRun {
    let mut stage = stage(run, 0);
    stage.stage_id = stage_id.into();
    stage.kind = Some(kind);
    stage.state = state;
    stage.finished_at = Some(t(30));
    stage
}

fn review_fail(run: &PipelineRun) -> StageRun {
    let mut review = settled(run, "review", StageKind::Review, StageState::Completed);
    review.verdict = Some(Verdict::Fail);
    review.summary = Some(MISLEADING.into());
    review
}

#[test]
fn a_review_fail_whose_error_names_aether_timeout_and_budget_is_a_review_failure() {
    let outcome = failed_with("review", MISLEADING, |run| vec![review_fail(run)]);
    assert_eq!(outcome.failure, Some(FailureClass::Review));
    assert_eq!(outcome.failure_source, Some(ClassSource::Structure));
    assert!(outcome.is_scored(), "a review failure judged the work");
}

#[test]
fn deadlines_backends_and_cost_caps_are_read_from_the_stage_that_ended_the_run() {
    let timed_out = failed_with("review", "review failed", |run| {
        vec![settled(
            run,
            "review",
            StageKind::Review,
            StageState::TimedOut,
        )]
    });
    assert_eq!(timed_out.failure, Some(FailureClass::Timeout));
    let infra = failed_with("implement", "the work went wrong", |run| {
        let mut stage = settled(
            run,
            "implement",
            StageKind::Work,
            StageState::Failed {
                error: "gone".into(),
            },
        );
        stage.infrastructure_failure = true;
        vec![stage]
    });
    assert_eq!(infra.failure, Some(FailureClass::Infrastructure));
    let capped = failed_with("implement", "stage failed", |run| {
        let error = "cost budget of $2: $2.0100 spent".into();
        vec![settled(
            run,
            "implement",
            StageKind::Work,
            StageState::Failed { error },
        )]
    });
    assert_eq!(capped.failure, Some(FailureClass::Budget));
    let guard = failed_with(
        BUDGET_STAGE,
        "BLOCKED: the item's budget is used up: $1.00 spent of its $1.00 cap ($0.00 over)",
        |_| Vec::new(),
    );
    assert_eq!(guard.failure, Some(FailureClass::Budget), "the usage guard");
    let spent = failed_with(
        "implement",
        "BLOCKED: the item's budget is used up: $1.00 spent of its $1.00 cap ($0.00 over)",
        |_| Vec::new(),
    );
    assert_eq!(
        spent.failure,
        Some(FailureClass::Budget),
        "spent before dispatch"
    );
    let unpriced = failed_with(
        BUDGET_STAGE,
        "BLOCKED: cannot enforce the item's dollar budget: Aether reported usage",
        |_| Vec::new(),
    );
    assert_eq!(unpriced.failure, Some(FailureClass::Budget));
    let named = failed_with(BUDGET_STAGE, "BLOCKED: needs a token", |_| Vec::new());
    assert_eq!(
        named.failure,
        Some(FailureClass::Blocked),
        "a stage named budget is no budget stop"
    );
    let failed_agent = failed_with("implement", "stage failed", |run| {
        let error = "Stopped by its budget (cost budget of $2: $2.0100 spent); its live \
                     subtree was cancelled with it, 0 descendant(s) were live at the stop. Details are \
                     in the exhaustion.failed event."
            .into();
        let mut stage = settled(
            run,
            "implement",
            StageKind::Work,
            StageState::Failed { error },
        );
        stage.infrastructure_failure = true;
        vec![stage]
    });
    assert_eq!(
        failed_agent.failure,
        Some(FailureClass::Budget),
        "Aether's cost stop also marks the agent failed"
    );
    let disk = failed_with(
        "implement",
        "create_agent failed on a full disk 5 times (x)",
        |run| {
            let error = "create_agent failed on a full disk 5 times (x)".into();
            vec![settled(
                run,
                "implement",
                StageKind::Work,
                StageState::Failed { error },
            )]
        },
    );
    assert_eq!(
        disk.failure,
        Some(FailureClass::Infrastructure),
        "a 1.6.3 disk stop"
    );
    for class in [
        timed_out,
        infra,
        capped,
        guard,
        spent,
        unpriced,
        failed_agent,
        disk,
    ]
    .map(|o| o.failure.unwrap())
    {
        assert!(archon_core::outcome::UNSCORED_FAILURES.contains(&class));
    }
}

#[test]
fn words_alone_never_make_a_class_and_a_retried_slot_ends_with_its_last_try() {
    let worded = failed_with("implement", MISLEADING, |run| {
        let error = "Aether timed out; budget left".into();
        vec![settled(
            run,
            "implement",
            StageKind::Work,
            StageState::Failed { error },
        )]
    });
    assert_eq!(worded.failure, Some(FailureClass::Other));
    let checks = failed_with("test", MISLEADING, |run| {
        vec![settled(run, "test", StageKind::Test, StageState::Completed)]
    });
    assert_eq!(checks.failure, Some(FailureClass::Verification));
    // An infrastructure retry replaced the slot; the review then failed.
    let retried = failed_with("review", MISLEADING, |run| {
        let mut first = settled(run, "review", StageKind::Review, StageState::TimedOut);
        first.started_at = t(21);
        let mut last = review_fail(run);
        last.started_at = t(22);
        vec![first, last]
    });
    assert_eq!(retried.failure, Some(FailureClass::Review));
    let passed = failed_with("review", "Archon could not stop the agents", |run| {
        let mut review = settled(run, "review", StageKind::Review, StageState::Completed);
        review.verdict = Some(Verdict::Pass);
        vec![review]
    });
    assert_eq!(
        passed.failure,
        Some(FailureClass::Other),
        "a passed review failed nothing"
    );
}

#[test]
fn a_nested_review_is_read_as_the_gate_reads_it() {
    let claimed = |review: serde_json::Value| {
        move |run: &PipelineRun| {
            let mut work = settled(run, "implement", StageKind::Work, StageState::Completed);
            work.verdict = Some(Verdict::Pass);
            work.structured = Some(serde_json::json!({ "review": review.clone() }));
            vec![work]
        }
    };
    let failed = failed_with(
        "implement",
        "gate",
        claimed(serde_json::json!({"verdict": "FAIL"})),
    );
    assert_eq!(
        failed.failure,
        Some(FailureClass::Review),
        "the nested verdict failed"
    );
    let refused = serde_json::json!({"verdict": "pass", "unverified": "no reviewer ran"});
    let refused = failed_with("implement", "gate", claimed(refused));
    assert_eq!(
        refused.failure,
        Some(FailureClass::Review),
        "Archon refused the pass"
    );
    let passed = failed_with(
        "implement",
        "later",
        claimed(serde_json::json!({"verdict": "pass"})),
    );
    assert_eq!(
        passed.failure,
        Some(FailureClass::Other),
        "a passed review failed nothing"
    );
    let spaced = failed_with(
        "implement",
        "later",
        claimed(serde_json::json!({"verdict": "PASS\n"})),
    );
    assert_eq!(
        spaced.failure,
        Some(FailureClass::Other),
        "the gate reads a verdict on one line"
    );
    // The gate reads 400 characters of a verdict, so a longer one says what
    // those say: here a fail, though the whole text names no verdict.
    let long_fail = format!("FAIL{}x", "-".repeat(396));
    let capped = failed_with(
        "implement",
        "gate",
        claimed(serde_json::json!({"verdict": long_fail})),
    );
    assert_eq!(
        capped.failure,
        Some(FailureClass::Review),
        "the gate reads no more of a verdict than its cap"
    );
    let skip = serde_json::json!({"verdict": "skipped", "reason": "docs only"});
    let refused_skip = failed_with(
        "implement",
        "stage `implement` failed: the review this pipeline declares is not on record: \
         a skip needs reviewers here\n\nreport",
        claimed(skip.clone()),
    );
    assert_eq!(
        refused_skip.failure,
        Some(FailureClass::Review),
        "the gate refused the skip"
    );
    let accepted_skip = failed_with("implement", "stage `implement` failed: push", claimed(skip));
    assert_eq!(
        accepted_skip.failure,
        Some(FailureClass::Other),
        "the gate took the skip"
    );
    let legacy = failed_with("code-review", "later", |run| {
        let mut review = settled(run, "code-review", StageKind::Review, StageState::Completed);
        review.kind = None;
        review.verdict = Some(Verdict::Pass);
        vec![review]
    });
    assert_eq!(
        legacy.failure,
        Some(FailureClass::Other),
        "a kindless review that passed"
    );
    let unjudged = failed_with("review", "x", |run| {
        let error = "x".into();
        let mut old = settled(run, "review", StageKind::Work, StageState::Failed { error });
        old.kind = None;
        vec![old]
    });
    assert_eq!(
        unjudged.failure,
        Some(FailureClass::Other),
        "a kindless stage's id alone names no review"
    );
    let legacy_fail = failed_with("code-review", "x", |run| {
        let mut review = review_fail(run);
        review.stage_id = "code-review".into();
        review.kind = None;
        vec![review]
    });
    assert_eq!(
        legacy_fail.failure,
        Some(FailureClass::Review),
        "a kindless review that failed"
    );
}

#[test]
fn a_task_that_quotes_a_cost_budget_is_no_budget_stop() {
    for quoted in [
        "the change exceeds the cost budget of $2.00 stated in the PR",
        "cost budget of $5 is too small for this job",
        "cost budget of $5: the plan needs $9 spent on reviewers alone",
        "cost budget of $5: the plan needs $9 spent",
        "cost budget of $5: we have insufficient test time and the remaining day is spent",
        "cost budget of $5: ≥ $9 of my time spent",
        "Stopped by its budget (cost budget of $5: $5.0100 spent); this is my own explanation",
        "cost budget of $5: ≥ $9.0000 (for the smoke tests) spent",
        "cost budget of $5: not reported (by anyone) spent",
        "cost budget of $5: $9 spent",
        "cost budget of $2: $2.01 spent",
        "cost budget of $5.00: $5.0100 spent",
        "cost budget of $5: ≥ $9 (some unpriced) spent",
        "cost budget of $5: not reported (some unpriced) spent",
        // Amounts Aether never writes in a stop: a limit it spells another way
        // or refuses, and a spend that is short of the limit or not reported.
        "cost budget of $0.0000009: $0.0100 spent",
        "cost budget of $0: $0.0100 spent",
        "cost budget of $5: $4.9999 spent",
        "cost budget of $5: $0.0100 spent",
        "cost budget of $0.5: not reported spent",
        "cost budget of $0.5: not reported (usage not fully reported) spent",
        "Stopped by its budget (cost budget of $5: $5.0100 spent); no new subtree cancellation \
         was requested, 007 descendant(s) were live at the stop. Details are in the \
         exhaustion.failed event.",
        "Stopped by its budget (cost budget of $5: $5.0100 spent); no new subtree cancellation \
         was requested by the release plan",
        "Stopped by its budget (cost budget of $5: $5.0100 spent); its live subtree was cancelled \
         with it, many descendant(s) were live at the stop.",
        "Stopped by its budget (cost budget of $5: $5.0100 spent); no new subtree cancellation \
         was requested, 0 descendant(s) were live at the stop. This sentence describes a \
         fictional example from the review.",
        "Stopped by its budget (cost budget of $5: $5.0100 spent); no new subtree cancellation \
         was requested, 0 descendant(s) were live at the stop.",
        "cost budget of $5: $5.0100 spent (notional cost: as the reviewer sees it)",
        "cost budget of $5: $5.0100 spent, which the plan allowed",
        "cost budget of $1e3: $5.0100 spent",
        "cost budget of $5 or so: $5.0100 spent",
        " cost budget of $5: $5.0100 spent",
        "Stopped by its budget (cost budget of $5: $5.0100 spent); no new subtree cancellation \
         was requested, 0 descendant(s) were live at the stop. Details are in the \
         exhaustion.failed event. (notional cost: Claude Code reports list-price dollars)",
    ] {
        quoted_budget(quoted);
    }
}

#[test]
fn aethers_cost_stop_is_read_in_each_shape_it_takes() {
    let message = "Stopped by its budget (cost budget of $3: $3.0001 spent); no new subtree \
                   cancellation was requested, 2 descendant(s) were live at the stop. Details \
                   are in the exhaustion.failed event.";
    let label = StageOutcome::NOTIONAL_COST_LABEL;
    for stop in [
        "cost budget of $1: ≥ $1.0200 (some unpriced) spent".to_owned(),
        "cost budget of $0.5: ≥ $0.6000 (interrupted run, cost unknown) spent".to_owned(),
        "cost budget of $0.000001: $0.0100 spent".to_owned(),
        "cost budget of $0.0000001: $0.0000 spent".to_owned(),
        "cost budget of $5.00005: $5.0000 spent".to_owned(),
        message.to_owned(),
        format!("{message}{label}"),
        format!("cost budget of $2: $2.0100 spent{label}"),
    ] {
        let capped = failed_with("implement", "stage failed", |run| {
            let error = stop.clone();
            vec![settled(
                run,
                "implement",
                StageKind::Work,
                StageState::Failed { error },
            )]
        });
        assert_eq!(capped.failure, Some(FailureClass::Budget), "{stop}");
    }
}

fn quoted_budget(quoted: &'static str) {
    let review = failed_with("review", quoted, |run| {
        let mut lead = settled(
            run,
            "review",
            StageKind::Work,
            StageState::Failed {
                error: quoted.into(),
            },
        );
        lead.only_reviews = Some(true);
        vec![lead]
    });
    assert_eq!(review.failure, Some(FailureClass::Review), "{quoted}");
    let work = failed_with("implement", quoted, |run| {
        let error = quoted.into();
        vec![settled(
            run,
            "implement",
            StageKind::Work,
            StageState::Failed { error },
        )]
    });
    assert_eq!(work.failure, Some(FailureClass::Other), "{quoted}");
    assert!(work.is_scored(), "the task judged its own work");
}

/// A run whose work-kind `stage_id` failed its task, as the bundled review
/// pipeline's lead does; `only_reviews` is `None` on a 1.6.3 record.
fn failed_lead(
    pipeline: &str,
    only_reviews: Option<bool>,
    stage_id: &'static str,
    tallied: bool,
) -> Outcome {
    let stages = move |run: &PipelineRun| {
        let error = MISLEADING.into();
        let mut lead = settled(run, stage_id, StageKind::Work, StageState::Failed { error });
        lead.only_reviews = only_reviews;
        vec![lead]
    };
    captured(pipeline, stage_id, MISLEADING, stages, tallied)
}

#[test]
fn a_review_only_lead_that_fails_its_task_is_a_review_failure() {
    let review = failed_lead("review", Some(true), "review", false);
    assert_eq!(review.failure, Some(FailureClass::Review));
    assert_eq!(review.failure_source, Some(ClassSource::Structure));
    let named = failed_lead("review", Some(false), "review", false);
    assert_eq!(
        named.failure,
        Some(FailureClass::Other),
        "a recorded duty outranks the id"
    );
    let implement = failed_lead("direct", Some(false), "implement", false);
    assert_eq!(implement.failure, Some(FailureClass::Other));
}

#[test]
fn a_recorded_work_kind_wins_over_a_stage_id_that_says_review() {
    for (pipeline, stage_id) in [
        ("review", "review"),
        ("direct", "review"),
        ("review", "review-input"),
    ] {
        let unrelated = failed_lead(pipeline, None, stage_id, false);
        assert_eq!(
            unrelated.failure,
            Some(FailureClass::Other),
            "a 1.6.3 work stage is no review by its name: {pipeline} / {stage_id}"
        );
    }
    let tallied = failed_lead("review", None, "review", true);
    assert_eq!(
        tallied.failure,
        Some(FailureClass::Review),
        "a reviewer's recorded fail is what makes a 1.6.3 lead's failure a review's"
    );
    let holder = failed_lead("direct", Some(false), "implement", true);
    assert_eq!(
        holder.failure,
        Some(FailureClass::Review),
        "a stage whose reviewer failed its work, failing through fail_task"
    );
}

/// A recorded work kind stands unless a reviewer's verdict is on record: a
/// carried review that states none is no such record.
#[test]
fn a_carried_review_with_no_verdict_makes_no_review_of_a_work_stage() {
    let judged = |review: serde_json::Value| {
        failed_in("review", "review-input", "x", move |run| {
            let state = StageState::Completed;
            let mut work = settled(run, "review-input", StageKind::Work, state);
            assert!(work.only_reviews.is_none(), "a 1.6.3 record");
            work.verdict = Some(Verdict::Fail);
            work.structured = Some(serde_json::json!({ "review": review.clone() }));
            vec![work]
        })
    };
    for unstated in [
        serde_json::json!({}),
        serde_json::json!({"verdict": ""}),
        serde_json::json!({"verdict": "blocked"}),
        serde_json::json!({"verdict": 7}),
        serde_json::json!({"reviewers": [{"agent": "agt_01JB000000000000000000000R"}]}),
        serde_json::json!("fail"),
    ] {
        let outcome = judged(unstated.clone());
        assert_eq!(outcome.failure, Some(FailureClass::Other), "{unstated}");
        assert!(outcome.is_scored(), "the work stage judged its own work");
    }
    let stated = judged(serde_json::json!({"verdict": "fail"}));
    assert_eq!(stated.failure, Some(FailureClass::Review));
}

#[test]
fn a_stage_prefix_still_names_an_escalation_or_a_blocker() {
    let escalated = failed_with("implement", "ESCALATE: needs adaptive", |run| {
        vec![settled(
            run,
            "implement",
            StageKind::Work,
            StageState::Failed {
                error: "ESCALATE: x".into(),
            },
        )]
    });
    assert_eq!(escalated.failure, Some(FailureClass::Escalated));
    let blocked = failed_with("review", "BLOCKED: needs a token", |run| {
        vec![review_fail(run)]
    });
    assert_eq!(blocked.failure, Some(FailureClass::Blocked));
}

/// The daemon's budget stop fails the run itself, under a stage it did not
/// let run; a stage that ends its own task in those words blocked.
#[test]
fn a_stage_that_blocks_in_the_budget_stops_words_is_blocked() {
    let said = "BLOCKED: the item's budget is used up in the customer sandbox";
    let own = failed_with("implement", said, |run| {
        let error = said.into();
        let mut stage = settled(
            run,
            "implement",
            StageKind::Work,
            StageState::Failed { error },
        );
        stage.aether_agent = Some(agent(7));
        vec![stage]
    });
    assert_eq!(own.failure, Some(FailureClass::Blocked));
    let stop = "BLOCKED: the item's budget is used up: $1.00 spent of its $1.00 cap ($0.00 over)";
    let before_a_retry = failed_with("review", stop, |run| vec![review_fail(run)]);
    assert_eq!(
        before_a_retry.failure,
        Some(FailureClass::Budget),
        "the daemon stopped the next attempt; the last one did not say so"
    );
}

/// What a stage run recorded of its stop classes the run before the words the
/// daemon's budget guard put on the run's error.
#[test]
fn a_recorded_stop_outranks_the_budget_guards_words() {
    let used_up =
        "BLOCKED: the item's budget is used up: $1.00 spent of its $1.00 cap ($0.00 over)";
    let unpriced = "BLOCKED: cannot enforce the item's dollar budget: Aether reported usage \
                    without complete dollar cost";
    for words in [used_up, unpriced] {
        let flagged = failed_with("implement", words, |run| {
            let error = "the stage agent failed".into();
            let state = StageState::Failed { error };
            let mut stage = settled(run, "implement", StageKind::Work, state);
            stage.infrastructure_failure = true;
            vec![stage]
        });
        assert_eq!(
            flagged.failure,
            Some(FailureClass::Infrastructure),
            "{words}"
        );
        let late = failed_with("implement", words, |run| {
            let state = StageState::TimedOut;
            vec![settled(run, "implement", StageKind::Work, state)]
        });
        assert_eq!(late.failure, Some(FailureClass::Timeout), "{words}");
        let unstarted = failed_with(BUDGET_STAGE, words, |_| Vec::new());
        assert_eq!(unstarted.failure, Some(FailureClass::Budget), "{words}");
        let judged = failed_with("review", words, |run| vec![review_fail(run)]);
        assert_eq!(judged.failure, Some(FailureClass::Budget), "{words}");
    }
}

/// A stage's own blocker or escalation is read from the stage run that said
/// it, whatever the run's error opens with; a failure flagged infrastructure
/// is the backend's, even in a blocker's words.
#[test]
fn a_stages_own_stop_is_read_from_the_stage_run_that_said_it() {
    let own = |said: &'static str, infra: bool| {
        failed_with("implement", "stage `implement` failed", move |run| {
            let error = said.into();
            let state = StageState::Failed { error };
            let mut stage = settled(run, "implement", StageKind::Work, state);
            stage.infrastructure_failure = infra;
            vec![stage]
        })
    };
    let blocked = own("  BLOCKED: no push access", false);
    assert_eq!(blocked.failure, Some(FailureClass::Blocked));
    let escalated = own("ESCALATE: split the work", false);
    assert_eq!(escalated.failure, Some(FailureClass::Escalated));
    let unreviewable = own("REVIEWER INFRASTRUCTURE: bwrap failed twice", false);
    assert_eq!(
        unreviewable.failure,
        Some(FailureClass::Infrastructure),
        "reviewers that could not run are no review failure"
    );
    assert!(!unreviewable.is_scored());
    let backend = failed_with("implement", "BLOCKED: quota exhausted", |run| {
        let error = "BLOCKED: quota exhausted".into();
        let state = StageState::Failed { error };
        let mut stage = settled(run, "implement", StageKind::Work, state);
        stage.infrastructure_failure = true;
        vec![stage]
    });
    assert_eq!(
        backend.failure,
        Some(FailureClass::Infrastructure),
        "the record marks the backend, whatever its words"
    );
    assert!(!backend.is_scored());
}

/// One slot of a fan-out stage that failed in `error`, flagged or not.
fn slot(run: &PipelineRun, fan_index: u32, error: &str, infra: bool) -> StageRun {
    let error = error.into();
    let state = StageState::Failed { error };
    let mut stage = settled(run, "test", StageKind::Test, state);
    stage.fan_index = fan_index;
    stage.infrastructure_failure = infra;
    stage
}

/// The slot the run failed in the words of ended it: a sibling's cost stop,
/// read in its words, never outranks the flag the records put on that slot.
#[test]
fn the_slot_that_ended_the_run_outranks_a_siblings_cost_stop() {
    const CAPPED: &str = "cost budget of $5: $5.0000 spent";
    const DISK: &str = "create_agent failed on a full disk 5 times (No space left on device)";
    let ended_in = |words: &'static str| {
        failed_with("test", words, |run| {
            vec![slot(run, 0, CAPPED, true), slot(run, 1, DISK, true)]
        })
    };
    let disk = ended_in(DISK);
    assert_eq!(disk.failure, Some(FailureClass::Infrastructure));
    let capped = ended_in(CAPPED);
    assert_eq!(capped.failure, Some(FailureClass::Budget), "its own stop");
    let unquoted = ended_in("stage `test` failed: 2 of 2 agent(s) did not complete");
    assert_eq!(
        unquoted.failure,
        Some(FailureClass::Infrastructure),
        "a flag outranks words read in a sibling"
    );
    assert!(!disk.is_scored() && !capped.is_scored() && !unquoted.is_scored());
}

/// The run's own prefix never outranks the record of the stage run that
/// stopped it: its blocker stands, and a flagged slot stays the backend's.
#[test]
fn the_runs_prefix_never_outranks_the_stage_run_that_stopped_it() {
    let escalated = "ESCALATE: switch pipelines";
    let blocked = failed_with("test", escalated, |run| {
        vec![slot(run, 0, "BLOCKED: no push access", false)]
    });
    assert_eq!(blocked.failure, Some(FailureClass::Blocked));
    let backend = failed_with("test", "ESCALATE: backend gone", |run| {
        vec![
            slot(run, 0, "ESCALATE: backend gone", true),
            slot(run, 1, "BLOCKED: needs access", false),
        ]
    });
    assert_eq!(
        backend.failure,
        Some(FailureClass::Infrastructure),
        "the run ended in a flagged slot's words"
    );
    let own = failed_with("test", "BLOCKED: needs access", |run| {
        vec![
            slot(run, 0, "ESCALATE: split the work", false),
            slot(run, 1, "BLOCKED: needs access", false),
        ]
    });
    assert_eq!(
        own.failure,
        Some(FailureClass::Blocked),
        "the slot it quotes"
    );
}

/// Slots that failed in the same words are read as the driver read them,
/// lowest first: the flag on the slot that ended the run stands.
#[test]
fn slots_that_failed_in_the_same_words_are_read_lowest_first() {
    const WORDS: &str = "BLOCKED: needs access";
    let ended = |error: &'static str, flagged: [bool; 2]| {
        failed_with("test", error, move |run| {
            vec![
                slot(run, 0, WORDS, flagged[0]),
                slot(run, 1, WORDS, flagged[1]),
            ]
        })
    };
    let backend = ended(WORDS, [true, false]);
    assert_eq!(backend.failure, Some(FailureClass::Infrastructure));
    assert!(!backend.is_scored(), "the backend failed the slot it read");
    let agent = ended(WORDS, [false, true]);
    assert_eq!(agent.failure, Some(FailureClass::Blocked));
    let clipped = ended("BLOCKED: needs\n\n[… truncated by Archon]", [true, false]);
    assert_eq!(
        clipped.failure,
        Some(FailureClass::Infrastructure),
        "a clipped error is the lowest stopping slot's"
    );
}

/// A long blocker reaches the run clipped. The slot it was clipped from ended
/// the run, not a sibling that failed in the clipped words themselves.
#[test]
fn a_clipped_blocker_is_read_from_the_slot_it_was_clipped_from() {
    let kept = format!("BLOCKED: {}", "x".repeat(7_991));
    let long = format!("{kept} more details");
    let clipped = format!("{kept}\n\n[… truncated by Archon]");
    assert_eq!(StageOutcome::run_stop_error(&long), clipped);
    let ended = |flagged: [bool; 2]| {
        failed_with("test", &clipped, |run| {
            vec![
                slot(run, 0, &long, flagged[0]),
                slot(run, 1, &clipped, flagged[1]),
            ]
        })
    };
    let backend = ended([true, false]);
    assert_eq!(backend.failure, Some(FailureClass::Infrastructure));
    assert!(!backend.is_scored(), "the flag on the slot the driver read");
    assert_eq!(ended([false, true]).failure, Some(FailureClass::Blocked));
}

/// A spawn the daemon gave up on left no agent. An agent that fails its task
/// in the daemon's words judged its own work.
#[test]
fn a_spawn_failure_is_the_daemons_only_where_no_agent_ran() {
    for gave_up in [
        "create_agent failed on a full disk 5 times (No space left on device)",
        "create_agent kept failing: aether: internal: storage temporarily unavailable",
    ] {
        let spawn = |attached: bool| {
            failed_with("implement", "stage `implement` failed", move |run| {
                let error = gave_up.into();
                let mut stage = settled(
                    run,
                    "implement",
                    StageKind::Work,
                    StageState::Failed { error },
                );
                stage.aether_agent = attached.then(|| agent(7));
                vec![stage]
            })
        };
        let unspawned = spawn(false);
        assert_eq!(
            unspawned.failure,
            Some(FailureClass::Infrastructure),
            "{gave_up}"
        );
        assert!(!unspawned.is_scored(), "no agent judged the work");
        let quoted = spawn(true);
        assert_eq!(quoted.failure, Some(FailureClass::Other), "{gave_up}");
        assert!(quoted.is_scored(), "the agent failed its own task");
    }
}

/// archond's spawn preflight refuses a stage whose dollar budget it cannot
/// enforce before any agent exists: the budget stopped it, not the model.
#[test]
fn a_spawn_refused_for_an_unenforceable_stage_budget_is_a_budget_stop() {
    let refusal = ArchonError::Policy(format!(
        "{STAGE_BUDGET_UNENFORCEABLE}codex/gpt: Aether cost reporting is unavailable"
    ));
    let error = refused_at_spawn("implement", &refusal);
    let refused = |attached: bool| {
        let error = error.clone();
        failed_with("implement", &error.clone(), move |run| {
            let state = StageState::Failed {
                error: error.clone(),
            };
            let mut stage = settled(run, "implement", StageKind::Work, state);
            stage.aether_agent = attached.then(|| agent(7));
            vec![stage]
        })
    };
    let preflight = refused(false);
    assert_eq!(preflight.failure, Some(FailureClass::Budget));
    assert!(!preflight.is_scored(), "no model ran");
    let quoted = refused(true);
    assert_eq!(
        quoted.failure,
        Some(FailureClass::Other),
        "an agent's own words"
    );
    let other = ArchonError::Policy("codex/gpt is outside the model policy".into());
    let outside = refused_at_spawn("implement", &other);
    let policy = failed_with("implement", &outside.clone(), move |run| {
        let error = outside.clone();
        vec![settled(
            run,
            "implement",
            StageKind::Work,
            StageState::Failed { error },
        )]
    });
    assert_eq!(policy.failure, Some(FailureClass::Other));
}

/// Recovery fails a run it cannot resume after dropping the stage rows it
/// could not read, so the rows that remain do not say what stopped it.
#[test]
fn a_run_recovery_could_not_resume_is_an_infrastructure_failure() {
    let error = format!(
        "{}corrupt: decode stage run. `archon queue retry qi_x` runs it again once fixed",
        archon_core::run::UNRESUMABLE_RUN
    );
    let dropped = failed_with("review", &error, |run| vec![review_fail(run)]);
    assert_eq!(dropped.failure, Some(FailureClass::Infrastructure));
    assert!(!dropped.is_scored(), "no reviewer failed the work");
    let rowless = failed_with("review", &error, |_| Vec::new());
    assert_eq!(rowless.failure, Some(FailureClass::Infrastructure));
}

/// A record stage's agent that completes its task with a summary opening
/// `ESCALATE:` or `BLOCKED:` is failed by the gate for stating it: the run
/// is classed by those words of its own stage run, as a `fail_task` one is.
#[test]
fn a_completed_stage_that_states_a_stop_is_classed_by_its_own_words() {
    let stated = |summary: &'static str, headline: &str| {
        let error = format!(
            "stage `implement` failed: {headline}\n\n**Stage `implement` attempt 1: \
             {headline}**\n\n{summary}\n"
        );
        failed_with("implement", &error, |run| {
            let mut stage = settled(run, "implement", StageKind::Work, StageState::Completed);
            stage.summary = Some(summary.into());
            stage.verdict = Some(Verdict::Unknown);
            vec![stage]
        })
    };
    let said = archon_core::run::STATED_FAILURE;
    let escalated = stated("ESCALATE: this needs another pipeline", said);
    assert_eq!(escalated.failure, Some(FailureClass::Escalated));
    assert_eq!(escalated.failure_source, Some(ClassSource::Structure));
    let blocked = stated("  BLOCKED: the operator must grant access", said);
    assert_eq!(blocked.failure, Some(FailureClass::Blocked));
    let failed = stated("The work is wrong.\n\nVERDICT: FAIL", said);
    assert_eq!(failed.failure, Some(FailureClass::Other), "a stated fail");
    // Only the gate's own decision makes the summary's opening a stop.
    let passed_by = stated("ESCALATE: or so it says", "its scenario failed");
    assert_eq!(passed_by.failure, Some(FailureClass::Other));
}

/// The class of a run that failed under `ship` with `error` after a work stage
/// of that name, the id the daemon's own ship step fails a run under, ended in `state`.
fn after_a_stage_named_ship(state: StageState, infra: bool, error: &str) -> Option<FailureClass> {
    let wrote = |run: &PipelineRun| {
        let mut stage = settled(run, "ship", StageKind::Work, state.clone());
        stage.infrastructure_failure = infra;
        vec![stage]
    };
    failed_with("ship", error, wrote).failure
}

/// A delivery that failed is `ship` however a stage named `ship` ended before
/// it: completed, skipped by a steer, or one slot of a group its gate passed.
#[test]
fn the_daemons_ship_step_is_read_past_a_stage_named_ship() {
    let refused = "the remote refused the push: the branch has diverged";
    let unproved = "stage `ship`, which writes the ship record, never passed in this run, so \
                    there is nothing Archon can ship";
    let broke = || StageState::Failed {
        error: "it broke".into(),
    };
    let ended = [
        (StageState::Completed, false),
        (StageState::Cancelled, false),
        (StageState::TimedOut, false),
        (broke(), false),
        (broke(), true),
    ];
    for (state, infra) in ended {
        for error in [refused, unproved] {
            assert_eq!(
                after_a_stage_named_ship(state.clone(), infra, error),
                Some(FailureClass::Ship),
                "{state:?}, flagged {infra}: {error}"
            );
        }
        // The delivery names its own blocker: the stage's stop does not outrank it.
        let blocked = "BLOCKED: `origin` refused the push of `b`: protected branch";
        assert_eq!(
            after_a_stage_named_ship(state.clone(), infra, blocked),
            Some(FailureClass::Blocked),
            "{state:?}, flagged {infra}"
        );
    }
}

/// The stage named `ship` failed the run itself where the driver says so of
/// it, or the run failed in that stage run's own words: its records class it.
#[test]
fn a_stage_named_ship_that_failed_itself_is_no_ship_step() {
    for of_stage in [
        "stage `ship` failed: its scenario failed",
        "stage `ship` was aborted by a steer, and the stage to continue with no longer exists",
        "stage `ship`: the operator asked for another revision of the plan, but 5 is the limit",
        "team stage `ship` has no roles: stage `plan` passed without the swarm plan assigning them",
    ] {
        let completed = after_a_stage_named_ship(StageState::Completed, false, of_stage);
        assert_eq!(completed, Some(FailureClass::Other), "{of_stage}");
        let unrecorded = failed_with("ship", of_stage, |_| Vec::new()).failure;
        assert_eq!(unrecorded, Some(FailureClass::Other), "{of_stage}");
    }
    let timed_out = "stage `ship` failed: its agent ran out of time";
    assert_eq!(
        after_a_stage_named_ship(StageState::TimedOut, false, timed_out),
        Some(FailureClass::Timeout)
    );
    let said = |error: &str| StageState::Failed {
        error: error.into(),
    };
    let blocker = "BLOCKED: the deploy key is missing";
    assert_eq!(
        after_a_stage_named_ship(said(blocker), false, blocker),
        Some(FailureClass::Blocked)
    );
    // A backend that died in a blocker's words is the backend's failure still.
    assert_eq!(
        after_a_stage_named_ship(said(blocker), true, blocker),
        Some(FailureClass::Infrastructure)
    );
    let spawn = "could not start the stage's agent: the engine refused";
    assert_eq!(
        after_a_stage_named_ship(said(spawn), true, spawn),
        Some(FailureClass::Infrastructure)
    );
}

/// A ship stage named `ship` is the pipeline's own ship agent, by its kind or,
/// from before kinds were kept, by its id: its records class the run, as ever.
#[test]
fn a_ship_agent_named_ship_is_read_by_its_records() {
    let unstopped = "Archon could not stop the agents stage `ship` delegated to, so the run does \
                     not go on beside them: refused";
    for kind in [Some(StageKind::Ship), None] {
        let after = |state: StageState| {
            let wrote = |run: &PipelineRun| {
                let mut stage = settled(run, "ship", StageKind::Ship, state.clone());
                stage.kind = kind;
                vec![stage]
            };
            failed_with("ship", unstopped, wrote).failure
        };
        assert_eq!(
            after(StageState::TimedOut),
            Some(FailureClass::Timeout),
            "{kind:?}"
        );
        assert_eq!(
            after(StageState::Completed),
            Some(FailureClass::Ship),
            "{kind:?}"
        );
    }
}

/// A run of a pipeline whose first stage is a ship agent named `ship` that
/// failed to start left no stage run: the ship step never ran, so it is no delivery.
#[test]
fn a_run_that_failed_to_start_before_a_ship_agent_named_ship_is_no_ship_step() {
    let unstarted = failed_with("ship", "could not start the run: disk I/O error", |_| {
        Vec::new()
    });
    assert_eq!(unstarted.failure, Some(FailureClass::Other));
    let delivered = failed_with("ship", "the remote refused the push", |run| {
        vec![settled(
            run,
            "build",
            StageKind::Work,
            StageState::Completed,
        )]
    });
    assert_eq!(delivered.failure, Some(FailureClass::Ship));
}

/// One slot of a test stage named `ship` whose gate passes on any slot, as its
/// agent left it.
fn ship_slot(run: &PipelineRun, fan_index: u32, state: StageState) -> StageRun {
    let mut slot = settled(run, "ship", StageKind::Test, state);
    slot.fan_index = fan_index;
    slot.aether_agent = Some(agent(7 + fan_index));
    slot
}

/// A slot the gate passed over never claims the delivery that later failed in
/// the very words its agent failed its task in, whatever a sibling recorded.
#[test]
fn a_passed_over_slot_that_shares_the_deliverys_words_does_not_claim_it() {
    let refused = "the fast check `false` failed on the committed change (it ended with exit \
                   status: 1); fix what it reports, commit, and retry the item.";
    let said = || StageState::Failed {
        error: refused.into(),
    };
    let passed_over = |sibling: Option<(StageState, bool)>| {
        failed_with("ship", refused, |run| {
            let mut slots = vec![
                ship_slot(run, 0, said()),
                ship_slot(run, 1, StageState::Completed),
            ];
            if let Some((state, infra)) = sibling.clone() {
                let mut third = ship_slot(run, 2, state);
                third.infrastructure_failure = infra;
                slots.push(third);
            }
            slots
        })
    };
    let died = StageState::Failed {
        error: "the backend went away".into(),
    };
    for sibling in [
        None,
        Some((StageState::TimedOut, false)),
        Some((died, true)),
    ] {
        let delivery = passed_over(sibling.clone());
        assert_eq!(delivery.failure, Some(FailureClass::Ship), "{sibling:?}");
        assert!(
            delivery.is_scored(),
            "{sibling:?}: a failed delivery is a loss"
        );
    }
    // A spawn the daemon gave up on has no agent: the run ends in its words.
    let spawn = failed_with("ship", refused, |run| {
        let mut unspawned = ship_slot(run, 0, said());
        unspawned.aether_agent = None;
        unspawned.infrastructure_failure = true;
        vec![unspawned]
    });
    assert_eq!(spawn.failure, Some(FailureClass::Infrastructure));
}

/// No daemon writes a stage run without a name. Capture reads one by its
/// records alone, then refuses the outcome it cannot key by stage.
#[test]
fn a_stage_run_with_no_name_is_refused_and_stops_nothing() {
    for kind in [None, Some(StageKind::Review)] {
        let mut store = store();
        let item = store.insert_item(&item(None, "classed"), None).unwrap();
        let run = start(&mut store, &item.id);
        let error = "it went wrong".into();
        let mut unnamed = settled(&run, "", StageKind::Work, StageState::Failed { error });
        unnamed.kind = kind;
        store.upsert_stage_run(&unnamed).unwrap();
        fail(&mut store, &run, "", MISLEADING);
        let captured = store.capture_outcome(&store.run(&run.id).unwrap(), None, true);
        assert!(
            matches!(&captured, Err(archon_core::error::ArchonError::Invalid(why)) if why.contains("named")),
            "{kind:?}: {captured:?}"
        );
        assert_eq!(store.outcome(&run.id).unwrap(), None, "{kind:?}");
    }
}

/// Only a tally archond can have stored holds a reviewer's verdict: each fail
/// names its reviewer's agent, the commit it read and its findings.
#[test]
fn a_tally_archond_cannot_have_stored_is_no_review() {
    let lead_with = |tally: serde_json::Value| {
        let mut store = store();
        let item = store.insert_item(&item(None, "classed"), None).unwrap();
        let run = start(&mut store, &item.id);
        let error = MISLEADING.into();
        let lead = settled(
            &run,
            "review",
            StageKind::Work,
            StageState::Failed { error },
        );
        store.upsert_stage_run(&lead).unwrap();
        let key = review_tally_key(&lead.id);
        store.kv_set(&key, &tally.to_string()).unwrap();
        fail(&mut store, &run, "review", MISLEADING);
        let captured = store.capture_outcome(&store.run(&run.id).unwrap(), None, true);
        captured.map(|()| store.outcome(&run.id).unwrap().unwrap().failure)
    };
    for unstorable in [
        serde_json::json!([[{"agent": "agt_01JB000000000000000000000R", "head": "abc1234", "findings": ["a bug"]}]]),
        serde_json::json!({"fails": [], "told": "yes"}),
        serde_json::json!({"fails": [{"agent": "agt_r", "head": "abc1234", "findings": ["a bug"]}]}),
        serde_json::json!({"fails": [
            {"agent": "agt_not an agent", "head": "abc1234", "findings": ["a bug"]}
        ]}),
        serde_json::json!({"fails": [], "other_fails": [["agt_not an agent", "abc1234"]]}),
        serde_json::json!({"fails": [null]}),
        serde_json::json!({"fails": [{"agent": " "}]}),
        serde_json::json!({"fails": [{"agent": "not an agent"}]}),
        serde_json::json!({"fails": [{"agent": "agt_01JB000000000000000000000R"}]}),
        serde_json::json!({"fails": [{"agent": "agt_01JB000000000000000000000R", "head": "abc1234"}]}),
        serde_json::json!({"fails": [{"agent": "agt_01JB000000000000000000000R", "findings": ["a bug"]}]}),
        serde_json::json!({"fails": [
            {"agent": "not an agent", "head": "abc1234", "findings": ["a bug"]}
        ]}),
        serde_json::json!({"fails": [
            {"agent": "agt_01JB000000000000000000000R", "head": "the head", "findings": ["a bug"]}
        ]}),
        serde_json::json!({"fails": [], "other_fails": [["not an agent", "abc1234"]]}),
        serde_json::json!({"fails": [], "other_fails": [["agt_01JB000000000000000000000R", ""]]}),
    ] {
        let read = lead_with(unstorable.clone());
        assert!(
            matches!(read, Err(archon_core::error::ArchonError::Corrupt(_))),
            "{unstorable}: {read:?}"
        );
    }
    let titled = serde_json::json!({
        "fails": [{"agent": "agt_01JB000000000000000000000R", "head": "abc1234", "titles": []}], "told": false
    });
    assert_eq!(
        lead_with(titled).unwrap(),
        Some(FailureClass::Review),
        "a fail as 1.4.3 stored it"
    );
    let empty = lead_with(serde_json::json!({"fails": []}));
    assert_eq!(empty.unwrap(), Some(FailureClass::Other));
    let other = lead_with(
        serde_json::json!({"fails": [], "other_fails": [["agt_01JB000000000000000000000R", "abc1234"]]}),
    );
    assert_eq!(other.unwrap(), Some(FailureClass::Review));
}

/// The daemon ends a run in a slot's own words where it gave up on that slot,
/// as on a model-policy refusal: a sibling that timed out did not end it.
#[test]
fn a_sibling_stop_never_outranks_the_slot_whose_words_ended_the_run() {
    const REFUSED: &str = "model codex/gpt is outside this item's model policy";
    let refused = failed_with("test", REFUSED, |run| {
        let mut timed_out = settled(run, "test", StageKind::Test, StageState::TimedOut);
        timed_out.fan_index = 1;
        vec![slot(run, 0, REFUSED, false), timed_out]
    });
    assert_eq!(refused.failure, Some(FailureClass::Verification));
    assert!(refused.is_scored(), "the policy refusal ended the run");
    let unquoted = failed_with(
        "test",
        "stage `test` failed: 1 of 2 agent(s) timed out",
        |run| {
            let mut timed_out = settled(run, "test", StageKind::Test, StageState::TimedOut);
            timed_out.fan_index = 1;
            vec![slot(run, 0, REFUSED, false), timed_out]
        },
    );
    assert_eq!(
        unquoted.failure,
        Some(FailureClass::Timeout),
        "the gate's word"
    );
}

/// The gate's reason is read only where the driver writes it, right after
/// `stage `id` failed[ after N of M fix loop(s)]: `; an agent's words that
/// carry the same reason further in are no gate reason.
#[test]
fn a_gate_reason_is_read_only_where_the_driver_writes_it() {
    let review = archon_core::run::REVIEW_NOT_ON_RECORD;
    let stated = archon_core::run::STATED_FAILURE;
    let e2e = |error: String| {
        failed_with("e2e", &error, |run| {
            let mut test = settled(run, "e2e", StageKind::Test, StageState::Completed);
            test.verdict = Some(Verdict::Pass);
            test.summary = Some("ESCALATE: not mine".into());
            vec![test]
        })
    };
    for reason in [review, stated] {
        let impersonated = e2e(format!(
            "stage `e2e` failed: strict scenario gate failed: scenario import: {reason}: \
             a step has no id\n\nreport"
        ));
        assert_eq!(
            impersonated.failure,
            Some(FailureClass::Verification),
            "{reason}"
        );
    }
    let looped = failed_with(
        "implement",
        &format!("stage `implement` failed after 2 of 2 fix loop(s): {review}: no review\n\nr"),
        |run| {
            vec![settled(
                run,
                "implement",
                StageKind::Work,
                StageState::Completed,
            )]
        },
    );
    assert_eq!(
        looped.failure,
        Some(FailureClass::Review),
        "after fix loops"
    );
    let other_stage = failed_with(
        "implement",
        &format!("stage `review` failed: {review}: no review"),
        |run| {
            vec![settled(
                run,
                "implement",
                StageKind::Work,
                StageState::Completed,
            )]
        },
    );
    assert_eq!(
        other_stage.failure,
        Some(FailureClass::Other),
        "another stage's header"
    );
}

/// 1.6.3 wrapped a spawn it gave up on in its missing-workspace error and
/// flagged nothing: with no agent, that is still the daemon's spawn failure.
#[test]
fn a_spawn_failure_wrapped_by_a_missing_workspace_is_the_daemons() {
    const WRAPPED: &str = "workspace missing: /wt/alpha/x; the engine said: \
        create_agent kept failing: aether: internal: storage temporarily unavailable";
    let spawn = |attached: bool| {
        failed_with("implement", WRAPPED, move |run| {
            let error = WRAPPED.into();
            let mut stage = settled(
                run,
                "implement",
                StageKind::Work,
                StageState::Failed { error },
            );
            stage.aether_agent = attached.then(|| agent(7));
            vec![stage]
        })
    };
    let unspawned = spawn(false);
    assert_eq!(unspawned.failure, Some(FailureClass::Infrastructure));
    assert!(!unspawned.is_scored(), "no agent judged the work");
    let attached = spawn(true);
    assert_eq!(attached.failure, Some(FailureClass::Other), "an agent ran");
    let gone = failed_with("implement", "workspace missing: /wt/alpha/x", |run| {
        let error = "workspace missing: /wt/alpha/x; the engine said: tests failed".into();
        vec![settled(
            run,
            "implement",
            StageKind::Work,
            StageState::Failed { error },
        )]
    });
    assert_eq!(
        gone.failure,
        Some(FailureClass::Other),
        "the engine's own failure"
    );
}

/// An agent's plain task failure is the gate's to judge, never the run's
/// words, even where it repeats them: a sibling's recorded timeout stands.
#[test]
fn an_agents_task_failure_in_the_runs_words_does_not_end_the_run() {
    let report = format!(
        "stage `test` failed: gate all_pass failed: 0 of 3 passed\n\n{}",
        "x".repeat(9_000)
    );
    let clipped = StageOutcome::run_stop_error(&report);
    let ended = failed_with("test", &clipped, |run| {
        let mut long = slot(run, 0, &report, false);
        long.aether_agent = Some(agent(1));
        let mut copied = slot(run, 1, &clipped, false);
        copied.aether_agent = Some(agent(2));
        let mut timed_out = settled(run, "test", StageKind::Test, StageState::TimedOut);
        timed_out.fan_index = 2;
        vec![long, copied, timed_out]
    });
    assert_eq!(ended.failure, Some(FailureClass::Timeout));
    assert!(
        !ended.is_scored(),
        "the deadline stopped a slot of the group"
    );
}
