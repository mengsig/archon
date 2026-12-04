use std::path::Path;

use archon_aether::events::{AetherEvent, EventKind};
use archon_aether::wire::TaskResult;
use archon_core::aether_ids::AetherAgentId;
use archon_core::error::ArchonError;
use archon_core::protocol::Request;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, StageRun, StageState, review_tally_key};
use archon_daemon::pump;
use serde_json::{Value, json};

use crate::common::delivery::{change, pass_by, record};
use crate::common::{Harness, REVIEW_MODEL, git, reviewer_summary};
use crate::executor::adaptive_item;

pub(crate) struct Loop {
    pub(crate) h: Harness,
    item: QueueItem,
    pub(crate) lead: StageRun,
    pub(crate) reports: Vec<AetherAgentId>,
    pub(crate) capped_head: String,
    pub(crate) fixed: Value,
    pub(crate) first_id: String,
    pub(crate) new_id: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fixes {
    None,
    All,
    OnlyOne,
    OmittedEarlier,
    Large,
}

impl Loop {
    pub(crate) async fn at_cap(fixes: Fixes) -> Self {
        let (review, third) = Self::pending_cap(fixes).await;
        handle(&review.h, &third).await;
        review
    }

    pub(crate) async fn pending_cap(fixes: Fixes) -> (Self, AetherEvent) {
        let h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let lead = h.running().await.remove(0);
        let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
        let (first_id, first_head, first_read) =
            first_review(&h, &lead, &workspace, fixes == Fixes::OmittedEarlier).await;
        let third = change(&workspace);
        let mut findings = vec![
            json!({"title": "null check still bypassed", "blocking": true, "id": first_id, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}),
            json!({"title": "malformed record panics", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}),
        ];
        if fixes == Fixes::Large {
            findings.extend(large_findings());
        }
        let count = findings.len();
        let third_read = fail(
            &h,
            &lead,
            &third["commit"],
            Some(&first_head),
            json!(findings),
        );
        let reviewer = third_read.agent.as_ref().unwrap();
        let new_id = format!("{reviewer}:2");
        let mut addressed = vec![first_id.clone()];
        if fixes != Fixes::OnlyOne {
            addressed.extend((2..=count).map(|n| format!("{reviewer}:{n}")));
        }
        if !matches!(fixes, Fixes::None | Fixes::Large) {
            commit_fixes(
                &workspace,
                &addressed.iter().map(String::as_str).collect::<Vec<_>>(),
            );
        }
        let fixed = record(&workspace);
        let review = Self {
            h,
            item,
            lead,
            fixed,
            first_id,
            new_id,
            capped_head: third["commit"].as_str().unwrap().into(),
            reports: [first_read, third_read.clone()]
                .into_iter()
                .map(|e| e.agent.unwrap())
                .collect(),
        };
        (review, third_read)
    }

    pub(crate) async fn stage(&self) -> StageRun {
        self.h
            .ctx
            .store
            .lock()
            .await
            .stage_run(&self.lead.id)
            .unwrap()
    }

    async fn finish(&self) {
        finish(&self.h, &self.fixed, &self.reports).await;
    }

    async fn cannot_fix(&self) {
        let outcome = StageOutcome::Failed {
            error: "could not fix every blocker".into(),
            infra: false,
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(8),
            self.h.settle_running(|_| outcome.clone()),
        )
        .await
        .expect("reporting the failed stage settles the cap");
    }

    async fn workspace(&self) -> std::path::PathBuf {
        self.h
            .ctx
            .store
            .lock()
            .await
            .run(&self.lead.run)
            .unwrap()
            .workspace
    }
}

pub(crate) async fn finish(h: &Harness, fixed: &Value, approvals: &[AetherAgentId]) {
    assert!(!approvals.is_empty());
    let mut built = fixed.clone();
    built["review"] = pass_by(approvals)["review"].clone();
    let result = StageOutcome::Completed {
        summary: "Reviewed".into(),
        structured: Some(built),
    };
    h.settle_running(|_| result.clone()).await;
}

async fn first_review(
    h: &Harness,
    lead: &StageRun,
    workspace: &Path,
    omit_earlier: bool,
) -> (String, Value, AetherEvent) {
    let first = change(workspace);
    let mut findings = vec![
        json!({"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}),
    ];
    if omit_earlier {
        findings.push(json!({"title": "an earlier blocker was omitted", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}));
    }
    let first_read = fail(h, lead, &first["commit"], None, json!(findings));
    let first_id = format!("{}:1", first_read.agent.as_ref().unwrap());
    handle(h, &first_read).await;
    (first_id, first["commit"].clone(), first_read)
}

fn commit_fixes(workspace: &Path, ids: &[&str]) {
    std::fs::write(workspace.join("change.txt"), "checked inputs\n").unwrap();
    git(workspace, &["add", "change.txt"]);
    let trailers = ids
        .iter()
        .map(|id| format!("Review-Fix: {id}"))
        .collect::<Vec<_>>()
        .join("\n");
    git(
        workspace,
        &["commit", "-qm", "Fix input validation", "-m", &trailers],
    );
}

pub(crate) fn fail(
    h: &Harness,
    lead: &StageRun,
    head: &Value,
    base: Option<&Value>,
    findings: Value,
) -> AetherEvent {
    reporter(
        h,
        lead,
        json!({"verdict": "fail", "head": head, "base": base, "findings": findings}),
    )
}

pub(crate) fn reporter(h: &Harness, lead: &StageRun, verdict: Value) -> AetherEvent {
    let parent = lead.aether_agent.clone().unwrap();
    let reviewer = h.backend.delegate(&parent, REVIEW_MODEL);
    report_event(h, lead, &reviewer, verdict)
}

fn report_event(
    h: &Harness,
    lead: &StageRun,
    reviewer: &AetherAgentId,
    verdict: Value,
) -> AetherEvent {
    h.backend.complete_delegated(reviewer, verdict.clone());
    AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: lead.aether_agent.clone(),
        run: None,
        kind: EventKind::TaskCompleted {
            result: TaskResult {
                summary: reviewer_summary(&verdict).into(),
                structured: Some(verdict),
                artifacts: Vec::new(),
            },
        },
    }
}

pub(crate) async fn handle(h: &Harness, event: &AetherEvent) {
    tokio::time::timeout(
        std::time::Duration::from_secs(8),
        pump::handle_fleet_event(&h.ctx, event),
    )
    .await
    .expect("a review event does not deadlock")
    .unwrap();
}

#[tokio::test]
async fn cancellation_while_waiting_for_fixes_captures_the_outcome() {
    use archon_core::run::TalliedFails;

    let review = Loop::at_cap(Fixes::None).await;
    let tally = read_tally(&review.h, &review.lead).await;
    assert!(tally["lead_wait"].is_string(), "{tally}");
    let fails: TalliedFails = serde_json::from_value(tally).unwrap();
    assert_eq!(fails.reviewers(), review.reports.len());
    review
        .h
        .cli(Request::CancelItem {
            item: review.item.id.clone(),
            reason: Some("cancel during capped fix wait".into()),
        })
        .await
        .unwrap();
    let store = review.h.ctx.store.lock().await;
    let outcome = store
        .outcome(&review.lead.run)
        .unwrap()
        .expect("cancelled run outcome");
    assert_eq!(outcome.run, review.lead.run);
    assert!(!outcome.is_win());
}

/// At the cap the lead commits its fixes and finishes: Archon escalates with the
/// open blockers instead of delegating a third reviewer, whatever the lead reports.
#[tokio::test]
async fn committed_fixes_at_the_cap_finish_and_escalate() {
    let mut review = Loop::at_cap(Fixes::None).await;
    assert_eq!(review.stage().await.state, StageState::Running);
    let workspace = review.workspace().await;
    commit_fixes(&workspace, &[&review.first_id, &review.new_id]);
    review.fixed = record(&workspace);
    tokio::time::timeout(std::time::Duration::from_secs(8), review.h.dispatch())
        .await
        .expect("the sweep sees the committed fixes");
    assert_eq!(review.stage().await.state, StageState::Running);
    assert_eq!(confirmation_notes(&review.h), 0);
    review.finish().await;
    let StageState::Failed { error } = review.stage().await.state else {
        panic!("a capped review escalates however the lead finishes");
    };
    assert!(StageOutcome::ends_run(&error), "{error}");
    assert!(error.contains("failed 2 rounds"), "{error}");
    assert!(error.contains(&review.new_id), "{error}");
    assert!(!matches!(
        review.h.state(&review.item.id).await,
        QueueState::Succeeded { .. }
    ));
}

#[tokio::test]
async fn partial_commit_evidence_still_escalates_at_the_cap() {
    let review = Loop::at_cap(Fixes::OnlyOne).await;
    assert_eq!(review.stage().await.state, StageState::Running);
    review.h.dispatch().await;
    assert_eq!(confirmation_notes(&review.h), 0);
    review.cannot_fix().await;
    let StageState::Failed { error } = review.stage().await.state else {
        panic!("a partial fix must escalate");
    };
    assert!(error.contains("failed 2 rounds"), "{error}");
    assert!(
        !review
            .h
            .backend
            .messages()
            .iter()
            .any(|(_, note)| note.contains("exactly one reviewer"))
    );
}

#[tokio::test]
async fn omitted_blockers_stay_in_the_prompt_and_count_at_the_cap() {
    let (review, third) = Loop::pending_cap(Fixes::OmittedEarlier).await;
    let prior_id = format!("{}:2", review.reports[0]);
    let notes = review.h.backend.messages();
    let note = &notes.last().unwrap().1;
    assert!(
        note.contains(&prior_id) && note.contains("an earlier blocker was omitted"),
        "{note}"
    );
    handle(&review.h, &third).await;
    review.cannot_fix().await;
    let stage = review.stage().await;
    let StageState::Failed { error } = stage.state else {
        panic!("the omitted blocker still needs a committed fix");
    };
    assert!(error.contains("failed 2 rounds"), "{error}");
    let history = &stage.structured.unwrap()["review_rounds"];
    assert!(history["findings"][&prior_id]["resolved_in"].is_null());
    assert_eq!(
        history["rounds"][0]["reviews"][0]["next_round_resolved"],
        false
    );
}

#[tokio::test]
async fn a_lead_failing_its_cap_handoff_still_escalates() {
    let review = Loop::at_cap(Fixes::All).await;
    let stopped = StageOutcome::Failed {
        error: "ESCALATE: the review round cap was reached and I cannot finish the handoff".into(),
        infra: false,
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(8),
        review.h.settle_running(|_| stopped.clone()),
    )
    .await
    .expect("the failed handoff settles within the test bound");
    review.h.dispatch().await;
    let QueueState::Failed { error, .. } = review.h.state(&review.item.id).await else {
        panic!("a capped lead failing must fail the item");
    };
    assert!(error.contains("failed 2 rounds"), "{error}");
    assert!(review.h.running().await.is_empty());
}

#[tokio::test]
async fn a_new_blocker_from_an_existing_parallel_reviewer_is_in_the_escalation() {
    let (review, third) = Loop::pending_cap(Fixes::All).await;
    let peer = review
        .h
        .backend
        .delegate(review.lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    handle(&review.h, &third).await;
    let parallel_fail = report_event(
        &review.h,
        &review.lead,
        &peer,
        json!({
            "verdict": "fail", "head": review.capped_head,
            "findings": [{"title": "late parallel blocker", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]
        }),
    );
    handle(&review.h, &parallel_fail).await;
    assert_eq!(review.stage().await.state, StageState::Running);
    review.cannot_fix().await;
    let StageState::Failed { error } = review.stage().await.state else {
        panic!("the new blocker also needs a committed fix");
    };
    assert!(error.contains("late parallel blocker"), "{error}");
    assert_eq!(confirmation_notes(&review.h), 0);
}

/// The findings notes delivered, each checked to be Archon's own trigger:
/// a message would reach the lead labelled an operator instruction.
pub(crate) fn findings_notes(h: &Harness) -> Vec<String> {
    let findings = |note: &String| note.starts_with("These blocking findings are open");
    let messages = h.backend.messages().into_iter().map(|(_, note)| note);
    let notes: Vec<String> = h
        .backend
        .notes()
        .into_iter()
        .map(|(_, note)| note)
        .collect();
    assert_eq!(
        messages.filter(findings).count(),
        notes.iter().filter(|note| findings(note)).count(),
        "every findings note is sent as Archon's"
    );
    notes.into_iter().filter(findings).collect()
}

pub(crate) async fn use_issued_probe_rules(h: &Harness, lead: &StageRun) {
    let spawn = h.kv(&format!("spawn_request:{}", lead.id)).await.unwrap();
    let spawn: Value = serde_json::from_str(&spawn).unwrap();
    let issued = spawn["request"]["instructions"].as_str().unwrap();
    let marker = archon_pipeline::contract::FIX_REVIEW_RULE;
    assert!(issued.contains(marker));
    let prior = issued
        .replace(marker, "")
        .replace(archon_pipeline::child_brief::INSPECTION_RULE, "");
    assert!(!archon_pipeline::contract::has_fix_review_order(&prior));
    crate::link_common::amend_spawn_request(&h.ctx, lead, "instructions", json!(prior)).await;
}

#[tokio::test]
async fn a_paired_pre_existing_defect_does_not_consume_a_fix_round() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    std::fs::write(workspace.join("settings.txt"), "invalid numbers\n").unwrap();
    git(&workspace, &["add", "settings.txt"]);
    let first = change(&workspace);
    let failed = fail(
        &h,
        &lead,
        &first["commit"],
        None,
        json!([{
            "title": "Missing validation", "blocking": true, "citation": "Validate input",
            "probe": {"command": "test input", "expected": "rejected", "observed": "accepted"}
        }]),
    );
    handle(&h, &failed).await;
    let first_reviewer = failed.agent.unwrap();
    let id = format!("{first_reviewer}:1");
    let before = findings_notes(&h);
    assert!(before[0].contains(first["commit"].as_str().unwrap()));

    commit_fixes(&workspace, &[&id]);
    let fixed = record(&workspace);
    let follow_up = json!({"title": "Blank settings produce a confusing error", "blocking": true,
        "classification": "pre-existing", "failure_scenario": "Empty settings report invalid numbers",
        "paired_heads": {"path": "settings.txt",
            "first": {"head": first["commit"], "line": 1, "quote": "invalid numbers"},
            "delivered": {"head": fixed["commit"], "line": 1, "quote": "invalid numbers"}}});
    let delta = reporter(
        &h,
        &lead,
        json!({"verdict": "fail", "head": fixed["commit"],
        "base": first["commit"], "resolved_findings": [id], "findings": [follow_up]}),
    );
    handle(&h, &delta).await;
    let tally = read_tally(&h, &lead).await;
    assert_eq!(tally["fails"].as_array().unwrap().len(), 1, "{tally}");
    assert_eq!(
        tally["reports"][1]["findings"][0]["blocking"], false,
        "{tally}"
    );
    assert_eq!(findings_notes(&h), before);

    finish(&h, &fixed, &[first_reviewer, delta.agent.unwrap()]).await;
    h.dispatch().await;
    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
}

/// Only open blockers start another review. A pass whose findings are all
/// follow-ups gets no note: the lead looped on such notes until it timed out.
#[tokio::test]
async fn follow_up_findings_start_no_further_review() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let findings = json!([
        {"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}},
        {"title": "rename the helper", "blocking": false}
    ]);
    let failed = fail(&h, &lead, &first["commit"], None, findings);
    let blocker = format!("{}:1", failed.agent.as_ref().unwrap());
    handle(&h, &failed).await;
    let notes = findings_notes(&h);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains(&blocker), "{}", notes[0]);
    assert!(!notes[0].contains("rename the helper"), "{}", notes[0]);

    let second = change(&workspace);
    let verdict = json!({
        "verdict": "pass", "head": second["commit"], "base": first["commit"],
        "resolved_findings": [blocker],
        "findings": [{"title": "tidy the docs", "blocking": false}]
    });
    handle(&h, &reporter(&h, &lead, verdict)).await;
    assert_eq!(
        findings_notes(&h).len(),
        1,
        "a follow-up-only pass is told nothing"
    );
    assert_eq!(h.running().await[0].id, lead.id, "the lead keeps its turn");
}

/// A later review that leaves a blocker open sends the same list again. Its
/// note is keyed by that reviewer, so it is delivered, and a replay is not.
#[tokio::test]
async fn a_later_review_leaving_a_blocker_open_tells_the_lead_again() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let findings = json!([
        {"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}},
        {"title": "rename the helper", "blocking": false}
    ]);
    let failed = fail(&h, &lead, &first["commit"], None, findings);
    let blocker = format!("{}:1", failed.agent.as_ref().unwrap());
    handle(&h, &failed).await;

    let second = change(&workspace);
    let verdict = json!({
        "verdict": "pass", "head": second["commit"], "base": first["commit"],
        "findings": [{"title": "tidy the docs", "blocking": false}]
    });
    let passed = reporter(&h, &lead, verdict);
    handle(&h, &passed).await;
    let notes = findings_notes(&h);
    assert_eq!(
        notes.len(),
        2,
        "the open blocker is listed again: {notes:?}"
    );
    assert_eq!(notes[0], notes[1], "the same list");
    assert!(notes[1].contains(&blocker), "{}", notes[1]);
    handle(&h, &passed).await;
    assert_eq!(findings_notes(&h).len(), 2, "a replay sends nothing new");
}

/// A delta review that upholds a blocker by ID and citation alone: the lead's next note
/// and the stored round keep the probe recorded for it. A second finding it lists under
/// that ID is a new one, a follow-up without a probe of its own, so no open blocker.
#[tokio::test]
async fn an_upheld_blocker_keeps_its_probe_and_a_repeat_of_its_id_follows_up() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    use_issued_probe_rules(&h, &lead).await;
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let findings = json!([{"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let failed = fail(&h, &lead, &first["commit"], None, findings);
    let blocker = format!("{}:1", failed.agent.as_ref().unwrap());
    handle(&h, &failed).await;

    // A second read of the same head: one round, short of the cap.
    let verdict = json!({
        "verdict": "fail", "head": first["commit"],
        "findings": [
            {"title": "still missing", "id": blocker, "blocking": true, "citation": "the request"},
            {"title": "UNRELATED NEW DEFECT", "id": blocker, "blocking": true, "citation": "a different rule", "failure_scenario": "another input panics"}
        ]
    });
    handle(&h, &reporter(&h, &lead, verdict)).await;
    let notes = findings_notes(&h);
    assert_eq!(
        notes.len(),
        2,
        "the open blocker is listed again: {notes:?}"
    );
    let probe = r#"probe: {"command":"cargo test","expected":"ok","observed":"FAILED"}"#;
    let upheld = format!("still missing (citation: the request; {probe})");
    assert!(notes[0].contains(probe), "{}", notes[0]);
    assert!(notes[1].contains(&upheld), "{}", notes[1]);
    assert!(notes[1].contains(&blocker), "{}", notes[1]);
    assert!(
        !notes[1].contains("UNRELATED NEW DEFECT"),
        "a repeat of the ID opens no blocker: {}",
        notes[1]
    );
    let tally = read_tally(&h, &lead).await;
    let listed = &tally["reports"][1]["findings"];
    assert_eq!(listed[0]["description"], json!(upheld), "{tally}");
    assert_eq!(listed[1]["blocking"], json!(false), "{tally}");
}

/// A capped review escalates a blocker as a re-review last worded it, with the probe it
/// then carried, under the blocker's ID: the first wording is only an earlier round's.
#[tokio::test]
async fn a_capped_escalation_names_a_blockers_latest_wording_and_probe() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let probe =
        |observed: &str| json!({"command": "cargo test", "expected": "ok", "observed": observed});
    let first = change(&workspace);
    let found = json!([{"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": probe("FAILED once")}]);
    let failed = fail(&h, &lead, &first["commit"], None, found);
    let blocker = format!("{}:1", failed.agent.as_ref().unwrap());
    handle(&h, &failed).await;
    let second = change(&workspace);
    let reprobed = json!([{"title": "still missing", "id": blocker, "blocking": true, "citation": "the request", "probe": probe("FAILED twice")}]);
    let upheld = fail(
        &h,
        &lead,
        &second["commit"],
        Some(&first["commit"]),
        reprobed,
    );
    handle(&h, &upheld).await;
    h.settle_running(|_| StageOutcome::Failed {
        error: "could not fix every blocker".into(),
        infra: false,
    })
    .await;

    let current = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    let StageState::Failed { error } = current.state else {
        panic!("the second failed round escalates");
    };
    let latest = r#"still missing (citation: the request; probe: {"command":"cargo test","expected":"ok","observed":"FAILED twice"})"#;
    assert!(error.contains(&format!("{latest} [{blocker}]")), "{error}");
    assert!(
        !error.contains(r#""FAILED once"}) ["#),
        "the replaced probe names no open ID: {error}"
    );
}

/// A resumed lead is handed the open findings under the blocker rule it was first issued:
/// the probe demotion only when its own contract states it, not the one rendered now.
#[tokio::test]
async fn a_resumed_lead_is_handed_the_blocker_rule_it_was_issued() {
    const DEMOTION: &str = "else Archon records it as a follow-up";
    for legacy in [false, true] {
        let h = Harness::new().await;
        adaptive_item(&h).await;
        let lead = h.running().await.remove(0);
        use_issued_probe_rules(&h, &lead).await;
        if legacy {
            let spawn = h.kv(&format!("spawn_request:{}", lead.id)).await;
            let spawn: Value = serde_json::from_str(&spawn.expect("a stored spawn")).unwrap();
            let issued = spawn["request"]["instructions"].as_str().unwrap();
            let rule = archon_pipeline::contract::PROBE_RULE;
            assert!(issued.contains(rule), "today's contract states it");
            let before = json!(issued.replace(rule, "Archon refuses a blocker with neither."));
            crate::link_common::amend_spawn_request(&h.ctx, &lead, "instructions", before).await;
        }
        let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
        let first = change(&workspace);
        let found = json!([{"title": "missing null check", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
        handle(&h, &fail(&h, &lead, &first["commit"], None, found)).await;

        h.backend.fail_agent(lead.aether_agent.as_ref().unwrap());
        h.settle_running(|_| StageOutcome::Failed {
            error: "engine died".into(),
            infra: true,
        })
        .await;
        h.dispatch().await;
        let resumed = h.running().await.remove(0);
        assert_ne!(lead.id, resumed.id);
        let prompt = h.backend.resumed_with(&resumed);
        assert!(prompt.contains("missing null check"), "{prompt}");
        assert!(prompt.contains("gives `citation`"), "{prompt}");
        assert_eq!(
            prompt.contains(DEMOTION),
            !legacy,
            "legacy {legacy}: {prompt}"
        );
    }
}

/// A lead issued its contract before blockers needed a probe is told, for the reviewer
/// that replaces an unreadable one, the shape that contract reads: a citation or evidence.
#[tokio::test]
async fn a_lead_issued_before_probes_pastes_the_shape_of_then_for_a_replacement() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let lead_id = lead.aether_agent.clone().unwrap();
    let spawn = h.kv(&format!("spawn_request:{}", lead.id)).await;
    let spawn: Value = serde_json::from_str(&spawn.expect("a stored spawn")).unwrap();
    let issued = spawn["request"]["instructions"].as_str().unwrap();
    let rule = archon_pipeline::contract::PROBE_RULE;
    assert!(issued.contains(rule), "today's contract states it");
    let before = json!(issued.replace(rule, "Archon refuses a blocker with neither."));
    crate::link_common::amend_spawn_request(&h.ctx, &lead, "instructions", before).await;

    let unreadable = h.backend.delegate(&lead_id, REVIEW_MODEL);
    let outcome = StageOutcome::Completed {
        summary: "complete_task:\n  verdict: pass\n  findings: []".into(),
        structured: None,
    };
    h.backend.complete_delegated_with(&unreadable, outcome);
    archon_daemon::executor::reviewer_settled(&h.ctx, &lead_id, &unreadable)
        .await
        .unwrap();
    let restated = format!("cannot count reviewer {unreadable}");
    let notes = h.backend.notes();
    let mut told = notes.iter().filter(|(_, note)| note.contains(&restated));
    let (_, note) = told.next().expect("the lead is told to replace it");
    assert!(note.contains("or \"evidence\" (a test name"), "{note}");
    assert!(
        !note.contains("\"probe\""),
        "not its contract's rule: {note}"
    );
}

/// Only a reviewer whose verdict was read is told the open blockers. Any
/// other child that settles, a helper or an unreadable reviewer, sends no copy.
#[tokio::test]
async fn only_a_read_reviewer_settle_sends_the_findings_note() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let lead_id = lead.aether_agent.clone().unwrap();
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let findings = json!([{"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    handle(&h, &fail(&h, &lead, &first["commit"], None, findings)).await;
    assert_eq!(findings_notes(&h).len(), 1, "the failed review is told");

    let helper = h.backend.delegate_as(&lead_id, REVIEW_MODEL, "worker");
    h.backend
        .complete_delegated(&helper, json!({"summary": "implemented"}));
    archon_daemon::executor::reviewer_settled(&h.ctx, &lead_id, &helper)
        .await
        .unwrap();
    let unreadable = h.backend.delegate(&lead_id, REVIEW_MODEL);
    let outcome = StageOutcome::Completed {
        summary: "complete_task:\n  verdict: pass\n  findings: []".into(),
        structured: None,
    };
    h.backend.complete_delegated_with(&unreadable, outcome);
    archon_daemon::executor::reviewer_settled(&h.ctx, &lead_id, &unreadable)
        .await
        .unwrap();
    assert_eq!(findings_notes(&h).len(), 1, "no copy for another child");
    let restated = format!("cannot count reviewer {unreadable}");
    assert!(
        h.backend.notes().iter().any(|(_, n)| n.contains(&restated)),
        "the unreadable reviewer is restated instead"
    );
}

/// A replay of a reviewer's settle resends the note that settle owed, even
/// when a verdict read since changed the open list: it never sends a second.
#[tokio::test]
async fn a_replay_after_the_open_list_changed_sends_no_second_note() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let findings = json!([{"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let first_read = fail(&h, &lead, &first["commit"], None, findings);
    handle(&h, &first_read).await;

    // A second read of the same head: one round, short of the cap.
    let findings = json!([{"title": "malformed record panics", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let second_read = fail(&h, &lead, &first["commit"], None, findings);
    let new_blocker = format!("{}:1", second_read.agent.as_ref().unwrap());
    handle(&h, &first_read).await;
    let notes = findings_notes(&h);
    assert_eq!(notes.len(), 1, "the replay resends its own note: {notes:?}");
    assert!(!notes[0].contains(&new_blocker), "{}", notes[0]);

    handle(&h, &second_read).await;
    handle(&h, &second_read).await;
    let notes = findings_notes(&h);
    assert_eq!(notes.len(), 2, "the second review is told once: {notes:?}");
    assert!(notes[1].contains(&new_blocker), "{}", notes[1]);
}

/// Aether settles a reviewer's task seconds before it lists the agent
/// completed: the note waits for `agent.completed` and lists that verdict.
#[tokio::test]
async fn a_verdict_read_when_its_agent_completes_is_told_then() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let findings = json!([{"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let verdict = json!({"verdict": "fail", "head": first["commit"], "findings": findings});
    let reviewer = review_settling_live(&h, &lead, verdict).await;
    assert!(
        findings_notes(&h).is_empty(),
        "an unread verdict sends no note"
    );
    agent_completed(&h, &lead, &reviewer).await;
    let notes = findings_notes(&h);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains(&format!("{reviewer}:1")), "{}", notes[0]);

    // A second read of the same head: one round, short of the cap.
    let findings = json!([{"title": "malformed record panics", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let verdict = json!({"verdict": "fail", "head": first["commit"], "findings": findings});
    let later = review_settling_live(&h, &lead, verdict).await;
    assert_eq!(
        findings_notes(&h).len(),
        1,
        "no stale list goes under {later}"
    );
    agent_completed(&h, &lead, &later).await;
    agent_completed(&h, &lead, &later).await;
    let notes = findings_notes(&h);
    assert_eq!(notes.len(), 2, "a replay sends no copy: {notes:?}");
    assert!(notes[1].contains(&format!("{later}:1")), "{}", notes[1]);
}

/// Parallel reviewers may read heads out of the order they were created in.
/// The note follows commit order, as the gate does, so a resolution at the
/// newer head stands over an older read that still listed the blocker.
#[tokio::test]
async fn a_resolution_at_a_newer_head_outranks_an_older_parallel_read() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let findings = json!([{"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let failed = fail(&h, &lead, &first["commit"], None, findings);
    let blocker = format!("{}:1", failed.agent.as_ref().unwrap());
    handle(&h, &failed).await;
    assert_eq!(findings_notes(&h).len(), 1, "the blocker is told once");

    let second = change(&workspace);
    let third = change(&workspace);
    let verdict = json!({
        "verdict": "pass", "head": third["commit"], "base": first["commit"],
        "resolved_findings": [blocker], "findings": []
    });
    let newer = reporter(&h, &lead, verdict);
    let still_open = json!([{"title": "null check still bypassed", "blocking": true, "id": blocker, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let older = fail(
        &h,
        &lead,
        &second["commit"],
        Some(&first["commit"]),
        still_open,
    );
    handle(&h, &newer).await;
    handle(&h, &older).await;
    let notes = findings_notes(&h);
    assert_eq!(
        notes.len(),
        1,
        "no note reopens a blocker resolved at a newer head: {notes:?}"
    );
}

/// A resolution counts only past every read that still lists the blocker. A
/// read on a diverged head that resolves it leaves the other branch's claim
/// open, whichever reviewer came first, as the gate holds it.
#[tokio::test]
async fn a_resolution_on_a_diverged_head_leaves_the_blocker_open() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let first = change(&workspace);
    let findings = json!([{"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let failed = fail(&h, &lead, &first["commit"], None, findings);
    let blocker = format!("{}:1", failed.agent.as_ref().unwrap());
    handle(&h, &failed).await;

    let kept = change(&workspace);
    let resolving = diverged_commit(&workspace, first["commit"].as_str().unwrap());
    git(&workspace, &["merge", "--no-edit", "--quiet", &resolving]);
    // A pass that keeps the blocker open explicitly: a second fail would cap the review.
    let continued = reporter(
        &h,
        &lead,
        json!({
            "verdict": "pass", "head": kept["commit"], "base": first["commit"],
            "resolved_findings": [{"id": blocker, "status": "open"}], "findings": []
        }),
    );
    let verdict = json!({
        "verdict": "pass", "head": resolving, "base": first["commit"],
        "resolved_findings": [blocker], "findings": []
    });
    let resolved = reporter(&h, &lead, verdict);
    handle(&h, &continued).await;
    handle(&h, &resolved).await;
    let notes = findings_notes(&h);
    assert!(notes.len() > 1, "the continued blocker is told: {notes:?}");
    let last = notes.last().unwrap();
    assert!(last.contains(&blocker), "the blocker stays open: {last}");
}

/// A fail on a diverged head that claims an earlier ID caps the review. Resolving only
/// the earlier blocker after the merge leaves the diverged claim open in the escalation.
#[tokio::test]
async fn a_continuation_from_a_diverged_head_stays_owed_at_the_cap() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let root = change(&workspace);
    let ours = change(&workspace);
    let findings = json!([{"title": "missing null check", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    // A whole read anchors the deltas from `root`, as the gate needs to judge them.
    let first = fail(&h, &lead, &ours["commit"], None, findings);
    let original = format!("{}:1", first.agent.as_ref().unwrap());
    handle(&h, &first).await;

    let side = diverged_commit(&workspace, root["commit"].as_str().unwrap());
    git(&workspace, &["merge", "--no-edit", "--quiet", &side]);
    let merged = git(&workspace, &["rev-parse", "HEAD"]).trim().to_owned();
    let claimed = json!([{"title": "side path skips the check", "blocking": true, "id": original, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
    let second = fail(&h, &lead, &json!(side), Some(&root["commit"]), claimed);
    let verdict = json!({
        "verdict": "pass", "head": merged, "base": root["commit"],
        "resolved_findings": [original], "findings": []
    });
    let resolution = reporter(&h, &lead, verdict);
    handle(&h, &second).await;
    handle(&h, &resolution).await;
    h.settle_running(|_| StageOutcome::Failed {
        error: "could not fix every blocker".into(),
        infra: false,
    })
    .await;
    let current = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    let StageState::Failed { error } = current.state else {
        panic!("the second failed round escalates");
    };
    let (_, last_round) = error
        .split_once("from the last round:")
        .expect("the escalation lists the last round");
    assert!(
        last_round.contains("side path skips the check"),
        "the diverged claim stays open: {error}"
    );
    assert!(
        !last_round
            .split(". Earlier rounds")
            .next()
            .unwrap()
            .contains("missing null check"),
        "the original is not reopened: {error}"
    );
}

/// A commit on `from` beside the branch, returned to the branch after.
fn diverged_commit(workspace: &Path, from: &str) -> String {
    let branch = git(workspace, &["rev-parse", "--abbrev-ref", "HEAD"]);
    git(workspace, &["checkout", "--quiet", "--detach", from]);
    std::fs::write(workspace.join("side.txt"), "a side change\n").expect("write");
    git(workspace, &["add", "side.txt"]);
    git(workspace, &["commit", "--quiet", "-m", "side change"]);
    let commit = git(workspace, &["rev-parse", "HEAD"]).trim().to_owned();
    git(workspace, &["checkout", "--quiet", branch.trim()]);
    assert_eq!(commit.len(), 40, "a full commit ID");
    commit
}

/// A new reviewer of `lead` whose task completed with `verdict` while Aether
/// still lists it live, and the pump handling that task's event.
async fn review_settling_live(h: &Harness, lead: &StageRun, verdict: Value) -> AetherAgentId {
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    h.backend.settle_delegated_task(&reviewer, verdict.clone());
    let mut event = child_event(lead, &reviewer);
    event.kind = EventKind::TaskCompleted {
        result: TaskResult {
            summary: reviewer_summary(&verdict).into(),
            structured: Some(verdict),
            artifacts: Vec::new(),
        },
    };
    handle(h, &event).await;
    reviewer
}

async fn agent_completed(h: &Harness, lead: &StageRun, reviewer: &AetherAgentId) {
    h.backend
        .end_delegated(reviewer, archon_core::ports::DescendantState::Completed);
    handle(h, &child_event(lead, reviewer)).await;
}

/// An `agent.completed` event of `lead`'s child `reviewer`.
fn child_event(lead: &StageRun, reviewer: &AetherAgentId) -> AetherEvent {
    AetherEvent {
        seq: 1,
        at: archon_core::now(),
        agent: Some(reviewer.clone()),
        task: None,
        parent: lead.aether_agent.clone(),
        run: None,
        kind: EventKind::AgentCompleted,
    }
}

fn confirmation_notes(h: &Harness) -> usize {
    h.backend
        .messages()
        .iter()
        .filter(|(_, note)| note.contains("exactly one reviewer"))
        .count()
}

fn large_findings() -> Vec<Value> {
    (1..=20).map(|n| json!({"title": format!("large report finding {n}: {}", "λ".repeat(180)), "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}})).collect()
}

fn full_handoff(workspace: &Path, prompt: &str) -> String {
    let path = prompt
        .split('`')
        .find(|word| word.starts_with(".archon/reports/review-findings-"))
        .expect("the prompt points to the full findings");
    assert!(prompt.len() < 1024 || !prompt.starts_with("The review"));
    assert!(
        !prompt.contains("large report finding 12"),
        "large details stay in the file"
    );
    std::fs::read_to_string(workspace.join(path)).unwrap()
}

#[tokio::test]
async fn a_fresh_lead_on_the_same_branch_gets_the_complete_oversized_findings() {
    let first = Loop::at_cap(Fixes::Large).await;
    let tally = read_tally(&first.h, &first.lead).await;
    let first_head = tally["reports"][0]["head"].as_str().unwrap();
    let workspace = first.workspace().await;
    first.cannot_fix().await;
    retry_on_branch(&first).await;
    let lead = first.h.running().await.remove(0);
    assert_ne!(first.lead.aether_agent, lead.aether_agent);
    let request = first
        .h
        .backend
        .requests()
        .into_iter()
        .find(|r| r.idempotency_key == lead.id.as_str())
        .expect("the new lead's spawn");
    let objective = request.objective.split_whitespace().collect::<Vec<_>>();
    let objective = objective.join(" ");
    assert!(
        objective.contains(&format!("The last review read `{}`", first.capped_head)),
        "{objective}"
    );
    assert!(
        objective.contains("Use your contract's fix review order for this delta."),
        "{objective}"
    );
    assert!(
        objective.contains(&format!(
            "Use `{first_head}` as the first head for paired evidence."
        )),
        "{objective}"
    );
    let handed = full_handoff(&workspace, &request.objective);
    assert_eq!(handed.lines().count(), 22, "one line per open ID");
    let capping = format!("{}:", first.reports[1]);
    for line in handed.lines() {
        let (id, _) = line.trim_start_matches("- ").split_once(": ").unwrap();
        assert!(
            id == first.first_id || id.starts_with(&capping),
            "unexpected finding in {line}"
        );
    }
}

#[tokio::test]
async fn a_permanent_report_write_failure_refuses_the_replacement_before_spawn() {
    let first = Loop::at_cap(Fixes::Large).await;
    let workspace = first.workspace().await;
    first.cannot_fix().await;
    let reports = workspace.join(".archon/reports");
    let denied = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(&reports).unwrap();
    std::fs::rename(&reports, workspace.join(".archon/saved-reports")).unwrap();
    std::os::unix::fs::symlink(denied.path(), &reports).unwrap();
    let issued = first.h.backend.requests().len();

    retry_on_branch(&first).await;
    let QueueState::Failed {
        error,
        run: Some(run),
    } = first.h.state(&first.item.id).await
    else {
        panic!("a replacement with an unavailable finding handoff fails");
    };
    assert!(
        error.contains("writing the complete review finding list"),
        "{error}"
    );
    assert_ne!(run, first.lead.run, "the retry reached its own stage");
    let stages = first.h.ctx.store.lock().await.stage_runs(&run).unwrap();
    assert_eq!(stages.len(), 1, "the replacement was reserved");
    assert!(
        stages[0].aether_agent.is_none(),
        "the replacement was not issued"
    );
    assert_eq!(first.h.backend.requests().len(), issued);
    assert!(denied.path().read_dir().unwrap().next().is_none());
}

async fn retry_on_branch(first: &Loop) {
    retry_on_branch_of(&first.h, &first.item).await;
}

pub(crate) async fn retry_on_branch_of(h: &Harness, item: &QueueItem) {
    h.cli(Request::RetryItem {
        item: item.id.clone(),
        model_plan: None,
        model_reasons: None,
        fresh: false,
        brief_append: None,
        stage_timeouts: Default::default(),
    })
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(12), h.dispatch())
        .await
        .expect("retry issues or refuses its lead");
}

#[tokio::test]
async fn oversized_open_findings_link_to_the_complete_list_after_a_resume() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let initial = change(&workspace);
    let event = fail(&h, &lead, &initial["commit"], None, json!(large_findings()));
    handle(&h, &event).await;
    let first = h.backend.messages();
    let first = full_handoff(&workspace, &first.last().unwrap().1);
    assert_eq!(first.lines().count(), 20);

    h.backend.fail_agent(lead.aether_agent.as_ref().unwrap());
    h.settle_running(|_| StageOutcome::Failed {
        error: "engine died".into(),
        infra: true,
    })
    .await;
    h.dispatch().await;
    let resumed = h.running().await.remove(0);
    assert_ne!(lead.id, resumed.id);
    let prompt = h.backend.resumed_with(&resumed);
    let full = full_handoff(&workspace, &prompt);
    assert_eq!(full, first);
    assert!(full.contains(&format!("{}:20: ", event.agent.unwrap())));
}

#[tokio::test]
async fn a_refused_finding_handoff_escalates_visibly() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let initial = change(&workspace);
    let event = fail(&h, &lead, &initial["commit"], None, json!(large_findings()));
    h.backend
        .fail_next_message(ArchonError::Forbidden("test refused the handoff".into()));
    handle(&h, &event).await;
    let stage = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    let StageState::Failed { error } = stage.state else {
        panic!("the refused handoff must be visible")
    };
    assert!(
        error.contains("review finding IDs could not be delivered"),
        "{error}"
    );
    assert!(error.starts_with("ESCALATE:"), "{error}");
}

#[tokio::test]
async fn an_upgraded_tally_restores_already_counted_findings_and_their_ordinals() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let initial = change(&workspace);
    let first = fail(
        &h,
        &lead,
        &initial["commit"],
        None,
        json!([
            {"title": "a follow-up", "blocking": false}, {"title": "older blocker", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
        ]),
    );
    let reviewer = first.agent.unwrap();
    seed_legacy_tally(&h, &lead, &reviewer, &initial["commit"]).await;
    // A second read of the same head: one round, short of the cap.
    let second = fail(
        &h,
        &lead,
        &initial["commit"],
        None,
        json!([{"title": "another blocker", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]),
    );
    handle(&h, &second).await;
    let notes = h.backend.messages();
    let note = &notes.last().unwrap().1;
    assert!(
        !note.contains(&format!("{reviewer}:1")),
        "a follow-up starts no review: {note}"
    );
    assert!(
        note.contains(&format!("{reviewer}:2: older blocker")),
        "the blocker keeps its ordinal: {note}"
    );
    handle(&h, &second).await;
    assert_eq!(
        h.backend.messages().len(),
        notes.len(),
        "replay keeps the same IDs"
    );
}

async fn seed_legacy_tally(h: &Harness, lead: &StageRun, reviewer: &AetherAgentId, head: &Value) {
    assert!(head.as_str().is_some_and(|head| head.len() == 40));
    let legacy = json!({"fails": [{"agent": reviewer, "head": head, "findings": ["older blocker"]}], "read": [reviewer]});
    let key = review_tally_key(&lead.id);
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &legacy.to_string())
        .unwrap();
}

#[tokio::test]
async fn a_forgotten_legacy_verdict_retains_its_blocker_without_an_extra_round() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let initial = change(&workspace);
    let first = fail(
        &h,
        &lead,
        &initial["commit"],
        None,
        json!([{"title": "older blocker", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]),
    );
    let reviewer = first.agent.unwrap();
    seed_legacy_tally(&h, &lead, &reviewer, &initial["commit"]).await;
    // A second read of the same head: one round, short of the cap.
    let second = fail(
        &h,
        &lead,
        &initial["commit"],
        None,
        json!([{"title": "new blocker", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]),
    );
    assert_ne!(second.agent.as_ref(), Some(&reviewer));
    h.backend.forget_delegated(&reviewer);
    handle(&h, &second).await;
    handle(&h, &second).await;
    let notes = h.backend.messages();
    let note = &notes.last().unwrap().1;
    let saved_id = format!("{reviewer}:1");
    assert!(
        note.contains(&format!("{saved_id}: older blocker")),
        "{note}"
    );
    let current = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    assert_eq!(current.state, StageState::Running);
    let tally = read_tally(&h, &lead).await;
    assert_eq!(tally["fails"].as_array().unwrap().len(), 2);
    assert_eq!(tally["reports"].as_array().unwrap().len(), 2);
    assert_eq!(tally["reports"][0]["head"], initial["commit"]);
}

pub(crate) async fn read_tally(h: &Harness, lead: &StageRun) -> Value {
    let key = review_tally_key(&lead.id);
    let store = h.ctx.store.lock().await;
    serde_json::from_str(&store.kv_get(&key).unwrap().unwrap()).unwrap()
}

#[tokio::test]
async fn a_pass_must_confirm_the_blocker_even_if_the_lead_omits_its_reviewer() {
    for (claim, named, whole, ship) in [
        ("omitted", false, false, false),
        ("still open", true, false, false),
        ("resolved", true, false, true),
        ("omitted", false, true, false),
        ("omitted", true, true, false),
        ("resolved", true, true, true),
    ] {
        let h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let lead = h.running().await.remove(0);
        let workspace = h.run(&item.id).await.workspace;
        let first = change(&workspace);
        let fail = fail(
            &h,
            &lead,
            &first["commit"],
            None,
            json!([{"title": "invalid input panics", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]),
        );
        handle(&h, &fail).await;
        let failed = fail.agent.unwrap();
        let id = format!("{failed}:1");
        let fixed = change(&workspace);
        let mut result = json!({"verdict": "pass", "head": fixed["commit"], "base": first["commit"], "findings": []});
        if whole {
            result.as_object_mut().unwrap().remove("base");
        }
        match claim {
            "still open" => {
                result["findings"] = json!([{"title": "still open", "blocking": false, "id": id}])
            }
            "resolved" => result["resolved_findings"] = json!([id]),
            _ => {}
        }
        let delta = reporter(&h, &lead, result);
        handle(&h, &delta).await;
        let mut approvals = vec![delta.agent.unwrap()];
        if named {
            approvals.push(failed);
        }
        finish(&h, &fixed, &approvals).await;
        h.dispatch().await;
        if ship {
            assert!(matches!(
                h.state(&item.id).await,
                QueueState::Succeeded { .. }
            ));
        } else {
            let QueueState::Failed { error, .. } = h.state(&item.id).await else {
                panic!("{claim}: a missing disposition must block shipping")
            };
            assert!(
                error.contains(&format!(
                    "no subsequent review confirmed blocker {id} resolved"
                )),
                "{error}"
            );
        }
    }
}

#[tokio::test]
async fn a_reopened_blocker_needs_a_resolution_after_the_reopening() {
    for close_again in [false, true] {
        let h = Harness::new().await;
        let item = adaptive_item(&h).await;
        let lead = h.running().await.remove(0);
        let workspace = h.run(&item.id).await.workspace;
        let initial = change(&workspace);
        let first = fail(
            &h,
            &lead,
            &initial["commit"],
            None,
            json!([{"title": "invalid input panics", "blocking": true, "failure_scenario": "a crafted input reaches it", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]),
        );
        handle(&h, &first).await;
        let first = first.agent.unwrap();
        let id = format!("{first}:1");
        let (b, fixed) = delta_pass(
            &h,
            &lead,
            &workspace,
            &initial["commit"],
            json!([id]),
            json!([]),
        )
        .await;
        let reopened = json!([{"title": "still open", "blocking": false, "id": id}]);
        let (c, last) =
            delta_pass(&h, &lead, &workspace, &fixed["commit"], json!([]), reopened).await;
        let mut reviewers = vec![first, b, c];
        let head = if close_again {
            let (d, closed) = delta_pass(
                &h,
                &lead,
                &workspace,
                &last["commit"],
                json!([id]),
                json!([]),
            )
            .await;
            reviewers.push(d);
            closed
        } else {
            last
        };
        finish(&h, &head, &reviewers).await;
        h.dispatch().await;
        check_reopened(&h, &item, &lead, &id, close_again).await;
    }
}

async fn delta_pass(
    h: &Harness,
    lead: &StageRun,
    workspace: &Path,
    base: &Value,
    resolved: Value,
    findings: Value,
) -> (AetherAgentId, Value) {
    let changed = change(workspace);
    assert_ne!(changed["commit"], *base);
    let review = reporter(
        h,
        lead,
        json!({"verdict": "pass", "head": changed["commit"], "base": base, "resolved_findings": resolved, "findings": findings}),
    );
    handle(h, &review).await;
    (review.agent.unwrap(), changed)
}

async fn check_reopened(h: &Harness, item: &QueueItem, lead: &StageRun, id: &str, closed: bool) {
    let stage = h.ctx.store.lock().await.stage_run(&lead.id).unwrap();
    let history = &stage.structured.unwrap()["review_rounds"];
    assert_eq!(
        history["rounds"][0]["reviews"][0]["next_round_resolved"],
        true
    );
    assert_eq!(
        history["rounds"][2]["reviews"][0]["finding_ids"],
        json!([id])
    );
    if closed {
        assert!(matches!(
            h.state(&item.id).await,
            QueueState::Succeeded { .. }
        ));
        assert_eq!(history["findings"][id]["resolved_in"]["number"], 4);
    } else {
        let QueueState::Failed { error, .. } = h.state(&item.id).await else {
            panic!("the reopened finding still blocks")
        };
        assert!(
            error.contains(&format!(
                "no subsequent review confirmed blocker {id} resolved"
            )),
            "{error}"
        );
        assert!(history["findings"][id]["resolved_in"].is_null());
    }
}
