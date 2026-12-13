//! What a built-in stage costs before it reads anything: its contract and
//! its prompt template, in bytes. Every stage pays them on every attempt,
//! so the budgets here fail a change that lets them grow back unnoticed.
//! `cargo test -p archon-pipeline --test contract_bytes -- --nocapture`
//! prints the table.

use std::path::Path;

use archon_core::catalog::{StageKind, WorkspaceMode};
use archon_pipeline::Catalog;
use archon_pipeline::contract::{self, TeamPart};
use archon_pipeline::spec::{PipelineSpec, Scenarios, StageSpec};

const WORKSPACE: &str = "/worktree";
/// The item's directory for reviewers' experiment copies, as terse as `WORKSPACE`.
const EXPERIMENTS: &str = "/experiments";
/// A model policy in words, about as long as a real allowlist's.
const POLICY: &str = "any model the policy allows";

/// Byte budgets, a little above what the built-ins weigh today. A work
/// stage's carries the tree-check rule and the foreground-check rule. Both
/// grew 100 B when the contract said the Aether parent never replies, and a
/// work stage's 200 B when the request's own constraints outranked its process.
const PLAIN_BUDGET: usize = 3_950;
/// Worktree service handoff (+161 B, #657) and path mapping (+157 B, #660),
/// after the service wording was shortened (-71 B, #661).
const WORKTREE_ADDITION: usize = 247;
/// Mapping brief paths for stages in read-only snapshots (#660).
const READONLY_ADDITION: usize = 115;
/// Checking the user's outcomes with the command's own exit status (#661).
const OUTCOME_ADDITION: usize = 70;
/// 3,550 before the verdict section asked for each finding's `blocking` mark,
/// 3,800 before it asked for `submit_verdict` ahead of `complete_task`.
const REVIEW_BUDGET: usize = 4_150;
const RECORD_BUDGET: usize = 1_550;
/// What asking a record holder to submit its result for precheck adds; 275
/// before it said how many corrections a malformed record gets, 325 before it
/// said finished work completes with a refused record rather than fails.
const RECORD_PRECHECK_BUDGET: usize = 425;
/// What holding a review adds: the record, the verdict, summary line and risk
/// call each reviewer returns, the blocking class and the round cap. 2,200
/// before it capped the reviewers a lead delegates at those its review names,
/// 2,300 before the cap's 30-minute end sat beside the delta-reviewer rule,
/// 2,400 before later rounds' blockers named a failure and the last pass read the final head,
/// 2,650 before a reviewer that could not run said `unable` and a later blocker its scenario.
const REVIEW_HOLDER_BUDGET: usize = 2_850;
/// What a work stage of a team pipeline adds: committing where the roles fork.
const RUN_TREE_BUDGET: usize = 550;
/// What judging the change's risk adds: the rubric, to the record stage and
/// to a review stage after it.
const RISK_BUDGET: usize = 1_350;
/// What the record stage's summary and evidence rules add.
const EVIDENCE_BUDGET: usize = 2_100;
/// What a build-only stage (`direct`) adds: no reviewer, no review on record,
/// and reviewed or risky work routed to adaptive.
const BUILD_ONLY_BUDGET: usize = 650;
/// What a strict scenario stage adds: the list it records, where its own
/// `fail` leads, and the private stack.
const STRICT_SCENARIO_BUDGET: usize = 850;
/// 131,000 before `e2e-strict` and `release-journey` added six stages of about 20.6 kB,
/// 152,000 before the building stages' user-outcome rule (#397), 153,300 before
/// the `blocking` mark and the review-only lead's verdict section, 156,000
/// before every verdict section asked for `submit_verdict`, 157,000 before a
/// strict stage's rule named what its `fail` needs to re-run setup, 157,500
/// before the review holders' reviewer-count rule, 157,800 before record prechecks,
/// 159,400 before the run-node rule, 162,100 before the cap's 30-minute end sat
/// beside the delta-reviewer rule, 162,500 before the record correction cap, 162,700
/// before later rounds' blockers named a failure and the last pass read the final head,
/// 163,300 before `unable` reviewers, later blockers' scenarios and records kept on refusal,
/// 164,500 before the request's own constraints outranked a stage's default process,
/// 167,500 before `direct` became the build-only lead that may delegate workers.
/// Add 4,991 B for service handoff (#657) and 5,718 B for contract and delegation
/// path mapping (#660). Subtract the 1,851 B saved by clearer wording (#661).
const TOTAL_BUDGET: usize = 172_000 + 4_991 + 5_718 - 1_851;

/// One built-in stage's fixed input, in bytes.
struct Cost {
    pipeline: String,
    stage: String,
    kind: StageKind,
    contract: usize,
    delegation: usize,
    prompt: usize,
}

fn contract_of(spec: &PipelineSpec, stage: &StageSpec) -> String {
    let team = spec.file.stages.iter().any(|s| s.kind == StageKind::Team);
    let part = match team {
        true => TeamPart::RunTree { branch: "archon/x" },
        false => TeamPart::Solo,
    };
    let mode = spec.file.pipeline.workspace;
    let experiments = Some(Path::new(EXPERIMENTS));
    contract::instructions(stage, mode, WORKSPACE, part, spec.owed(stage), experiments)
}

/// Every built-in stage but a team's roles, whose contract needs a slot.
fn costs() -> Vec<Cost> {
    let catalog = Catalog::builtin();
    let mut out = Vec::new();
    for name in catalog.names() {
        let spec = catalog.get(name).expect("a listed built-in loads");
        let mode = spec.file.pipeline.workspace;
        for stage in spec
            .file
            .stages
            .iter()
            .filter(|s| s.kind != StageKind::Team)
        {
            let delegates = stage.allow_delegation
                || spec
                    .review_duty(stage)
                    .is_some_and(|duty| duty.reviewers > 0);
            let delegation = match delegates {
                // Measured with `[models] effort_sizing` on, the longer section.
                true => {
                    let experiments = Some(Path::new(EXPERIMENTS));
                    contract::delegation_rules(mode, POLICY, 2, experiments, true).len()
                }
                false => 0,
            };
            out.push(Cost {
                pipeline: name.to_owned(),
                stage: stage.id.clone(),
                kind: stage.kind,
                contract: contract_of(spec, stage).len(),
                delegation,
                prompt: spec.prompts[&stage.prompt].len(),
            });
        }
    }
    assert!(out.len() > 20, "the built-ins have dozens of stages");
    out
}

fn cost_of<'a>(costs: &'a [Cost], pipeline: &str, stage: &str) -> &'a Cost {
    let found = costs
        .iter()
        .find(|c| c.pipeline == pipeline && c.stage == stage);
    found.unwrap_or_else(|| panic!("{pipeline} has no stage {stage}"))
}

/// The most a stage's contract may weigh; the record stage's and a review
/// holder's carry more rules than a plain stage's.
fn budget(spec: &PipelineSpec, stage: &StageSpec) -> usize {
    let owed = spec.owed(stage);
    assert_ne!(stage.kind, StageKind::Team, "team roles need a slot");
    assert!(
        !owed.refuses_review || owed.review.is_none(),
        "a build-only stage has no review duty"
    );

    let mut limit = match stage.kind {
        StageKind::Review | StageKind::Test => REVIEW_BUDGET,
        _ => PLAIN_BUDGET,
    };
    limit += match spec.file.pipeline.workspace {
        WorkspaceMode::Worktree => WORKTREE_ADDITION,
        WorkspaceMode::RepoReadonly => READONLY_ADDITION,
        WorkspaceMode::Scratch => 0,
    };
    if owed.ship_record || owed.review.is_some() {
        limit += RECORD_BUDGET;
    }
    if owed.requires_records() {
        limit += RECORD_PRECHECK_BUDGET;
    }
    if owed.review.is_some_and(|duty| duty.reviewers > 0) {
        limit += REVIEW_HOLDER_BUDGET;
    }
    if owed.refuses_review {
        limit += BUILD_ONLY_BUDGET;
    }
    let team = spec.file.stages.iter().any(|s| s.kind == StageKind::Team);
    if team && stage.kind == StageKind::Work {
        limit += RUN_TREE_BUDGET;
    }
    if owed.ship_record || stage.kind == StageKind::Review {
        limit += RISK_BUDGET;
    }
    if owed.ship_record {
        limit += EVIDENCE_BUDGET;
        if stage.kind == StageKind::Work {
            limit += OUTCOME_ADDITION;
        }
    }
    if stage.scenarios == Scenarios::Strict {
        limit += STRICT_SCENARIO_BUDGET;
    }
    limit
}

#[test]
fn built_in_contracts_stay_within_their_byte_budgets() {
    let catalog = Catalog::builtin();
    let costs = costs();
    let mut total = 0;
    let mut over = Vec::new();
    for cost in &costs {
        total += cost.contract + cost.delegation;
        println!(
            "BYTES {:<20} {:<10} {:<8} contract={:>5} delegation={:>5} prompt={:>5}",
            cost.pipeline,
            cost.stage,
            format!("{:?}", cost.kind).to_lowercase(),
            cost.contract,
            cost.delegation,
            cost.prompt
        );
        let spec = catalog
            .get(&cost.pipeline)
            .expect("a listed built-in loads");
        let stage = spec.stage(&cost.stage).expect("a listed stage");
        let limit = budget(spec, stage);
        if cost.contract > limit {
            over.push(format!(
                "{}/{}: {} B (limit {limit} B)",
                cost.pipeline, cost.stage, cost.contract
            ));
        }
    }
    println!("BYTES total contract+delegation = {total}");
    assert!(over.is_empty(), "contracts over their budget: {over:?}");
    // 139,966 B while every shipping pipeline ended in a ship agent; 130,312 B
    // once every delegation section carried the effort rubric; 153,088 B once
    // it named Aether's 16-reference limit.
    assert!(total <= TOTAL_BUDGET, "built-in contracts total {total} B");
}

/// `direct` is the cheapest path to a shipped change: one lead with the
/// same delegation rules as adaptive's, for workers only, a short prompt, no
/// review and no later stage.
#[test]
fn direct_is_the_cheapest_shipping_pipeline() {
    let costs = costs();
    let direct = cost_of(&costs, "direct", "implement");
    let adaptive = cost_of(&costs, "adaptive", "build");
    assert_eq!(
        direct.delegation, adaptive.delegation,
        "workers, as adaptive"
    );
    assert!(direct.contract < adaptive.contract, "no review section");
    // 1,600 B before the prompt carried the PR-body attribution rule, 1,700
    // before it said to run the full check in the foreground, 1,800 before it
    // asked for before and after evidence, 2,000 before it named the
    // re-queue hint for risky work, 2,100 before it deferred to fast checks,
    // 2,150 before the confirming review read the whole change when none had,
    // 2,250 before it self-checked the request and put the request's constraints first,
    // 2,800 before its lead could split work to workers instead of delegating reviewers.
    assert!(direct.prompt <= 3_000, "prompt is {} B", direct.prompt);
    let fixed = |pipeline: &str| -> usize {
        let stages = costs.iter().filter(|c| c.pipeline == pipeline);
        stages.map(|c| c.contract + c.delegation + c.prompt).sum()
    };
    let shipping = ["adaptive", "refactor", "performance", "swarm"];
    for other in shipping {
        assert!(
            fixed("direct") < fixed(other),
            "direct ({} B) is not cheaper than {other} ({} B)",
            fixed("direct"),
            fixed(other)
        );
    }
}

/// No built-in spends an agent on delivery, and each that delivers says
/// which stage's result archond ships.
#[test]
fn no_built_in_declares_a_ship_stage() {
    let catalog = Catalog::builtin();
    let mut shipping = 0;
    for name in catalog.names() {
        let spec = catalog.get(name).expect("a listed built-in loads");
        let agents = spec
            .file
            .stages
            .iter()
            .filter(|s| s.kind == StageKind::Ship);
        assert_eq!(agents.count(), 0, "{name} still has a ship agent");
        let Some(record) = spec.ship_record_stage() else {
            continue;
        };
        shipping += 1;
        let text = contract_of(spec, record);
        assert!(text.contains("\n## Ship record\n"), "{name}/{}", record.id);
        assert!(
            spec.prompts[&record.prompt].contains("your contract requires"),
            "{name}/{}: its prompt never points at the ship record",
            record.id
        );
    }
    assert_eq!(shipping, 5, "every repository-changing built-in ships");
}
