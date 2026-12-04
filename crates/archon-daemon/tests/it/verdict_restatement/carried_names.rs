//! A cold lead that delegated no reviewer ships on the earlier leads' review. The
//! reviewers its record names must make that pass themselves: the reader of the final
//! head is among them, and they are no more than a record names.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use archon_core::aether_ids::AetherAgentId;
use archon_core::autonomy::ReviewLevel;
use archon_core::protocol::Reply;
use archon_core::queue::{QueueItem, QueueState};
use archon_core::run::{StageOutcome, StageRun};
use archon_pipeline::review::MAX_NAMED_REVIEWERS;
use archon_queue::store::keys::STAGE_SPAWN_PREFIX;
use serde_json::{Value, json};

use super::records::{precheck, refusal};
use super::settle;
use crate::capped_retry::{lead_agent, retried, reviewed_item, strict_item};
use crate::common::delivery::{change, pass_by, record as unshipped};
use crate::common::{Harness, REVIEW_MODEL, completed, git};
use crate::deadline::stop_at_deadline;
use crate::early_end::{
    cold_after_a_fail_the_next_commit_s_reader_answered, cold_after_a_fix_one_reviewer_read,
    cold_after_an_amend_and_a_fail_one_delta_answered, cold_after_an_amend_and_a_fix_many_read,
    cold_after_an_amend_and_a_standing_fail, cold_after_fixes_each_read_from_the_one_before,
    cold_after_fixes_one_reviewer_also_read_together,
    cold_after_reads_of_a_fix_from_the_merge_base, cold_after_separately_answered_blockers,
    retire_model_of,
};
use crate::review_rounds::{handle, read_tally, reporter};

const SUMMARY: &str = "Shipped the reviewed head.";

/// Whatever proof policy the lead was issued, an evidenced blocker stays open.
#[tokio::test]
async fn an_untallied_review_holds_every_lead_to_one_evidence_rule() {
    for inspection in [true, false] {
        let h = Harness::new().await;
        let item = reviewed_item(&h, ReviewLevel::Standard).await;
        let first = h.running().await.remove(0);
        let lead = lead_agent(&first);
        let rule = archon_pipeline::child_brief::INSPECTION_RULE;
        let issued = h.backend.requests().remove(0).instructions;
        assert!(
            issued.contains(rule),
            "the initial lead was issued inspection proof"
        );
        if !inspection {
            crate::link_common::amend_spawn_request(
                &h.ctx,
                &first,
                "instructions",
                json!(issued.replace(rule, "")),
            )
            .await;
        }
        let reviewer = h.backend.delegate(&lead, REVIEW_MODEL);
        let workspace = h.run(&item.id).await.workspace;
        let base = git(&workspace, &["rev-parse", "HEAD"]);
        let unreviewed = change(&workspace);
        retire_model_of(&h, &first).await;
        h.settle_running(|_| completed("The change is ready."))
            .await;
        h.backend.complete_delegated(
            &reviewer,
            json!({
                "verdict": "fail",
                "head": unreviewed["commit"],
                "base": base,
                "findings": [{
                    "title": "Missing required label",
                    "blocking": true,
                    "citation": "The output must contain the label complete.",
                    "evidence": {"path": "change.txt", "line": 1, "quote": "a change"}
                }]
            }),
        );
        h.dispatch().await;
        h.dispatch().await;
        let cold = h.running().await.remove(0);
        assert_eq!(cold.attempt, 2);
        assert_ne!(lead_agent(&cold), lead);
        let told = refusal(precheck(&h, &cold, unreviewed).await);
        assert!(told.contains("Missing required label"), "{told}");
        assert!(!told.contains("Set `structured.review` to `"), "{told}");
    }
}

#[tokio::test]
async fn an_untallied_fix_review_keeps_its_previously_reviewed_base() {
    let h = Harness::new().await;
    let item = reviewed_item(&h, ReviewLevel::Standard).await;
    let first = h.running().await.remove(0);
    let lead = lead_agent(&first);
    let workspace = h.run(&item.id).await.workspace;
    let base = git(&workspace, &["rev-parse", "HEAD"]);
    let original = change(&workspace);
    let whole = reporter(
        &h,
        &first,
        json!({"verdict": "pass", "head": original["commit"], "base": base, "findings": []}),
    );
    handle(&h, &whole).await;
    let tally = read_tally(&h, &first).await;
    assert_eq!(tally["reports"][0]["head"], original["commit"]);

    let fixed = change(&workspace);
    let late = h.backend.delegate(&lead, REVIEW_MODEL);
    retire_model_of(&h, &first).await;
    h.settle_running(|_| completed("The change is ready."))
        .await;
    finish_untallied_review(
        &h,
        &late,
        json!({
            "verdict": "fail", "head": fixed["commit"], "base": original["commit"],
            "findings": [{
                "title": "Missing completion label",
                "blocking": true,
                "classification": "pre-existing",
                "failure_scenario": "Reading the first entry shows a change instead of complete.",
                "citation": "Each entry must show its completion label.",
                "evidence": {"path": "change.txt", "line": 1, "quote": "a change"},
                "paired_heads": {
                    "path": "change.txt",
                    "first": {"head": original["commit"], "line": 1, "quote": "a change"},
                    "delivered": {"head": fixed["commit"], "line": 1, "quote": "a change"}
                }
            }]
        }),
    );
    h.dispatch().await;
    h.dispatch().await;
    let cold = h.running().await.remove(0);
    assert_eq!(cold.attempt, 2);
    assert_ne!(lead_agent(&cold), lead);
    let told = refusal(precheck(&h, &cold, fixed).await);
    let (_, names) = offered(&told);
    assert_eq!(names, [whole.agent.unwrap().to_string(), late.to_string()]);
}

async fn wake(h: &Harness, first: &StageRun) -> StageRun {
    stop_at_deadline(h, first, true).await;
    let woken = h.running().await.remove(0);
    assert_ne!(woken.id, first.id);
    assert_eq!(lead_agent(&woken), lead_agent(first));
    woken
}

async fn retry_failed_lead(h: &Harness, item: &QueueItem, earlier: &StageRun) -> StageRun {
    h.settle_running(|_| StageOutcome::Failed {
        error: "the lead could not finish".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let cold = retried(h, item, false).await;
    assert_ne!(lead_agent(&cold), lead_agent(earlier));
    cold
}

fn finish_untallied_review(h: &Harness, agent: &AetherAgentId, verdict: Value) {
    h.backend.complete_delegated_with(
        agent,
        StageOutcome::Completed {
            summary: String::new(),
            structured: Some(verdict),
        },
    );
}

fn missing_completion_label() -> Value {
    json!({
        "title": "Missing completion label",
        "path": "change.txt",
        "blocking": true,
        "failure_scenario": "Reading the first entry shows a change instead of complete.",
        "citation": "Each entry must show its completion label.",
        "evidence": {"path": "change.txt", "line": 1, "quote": "a change"}
    })
}

fn pre_existing_completion_label(original: &Value, delivered: &Value) -> Value {
    let mut finding = missing_completion_label();
    finding["classification"] = json!("pre-existing");
    finding["paired_heads"] = json!({
        "path": "change.txt",
        "first": {"head": original["commit"], "line": 1, "quote": "a change"},
        "delivered": {"head": delivered["commit"], "line": 1, "quote": "a change"}
    });
    finding
}

async fn forget_resume_spawn(h: &Harness, woken: &StageRun) {
    let key = format!("{STAGE_SPAWN_PREFIX}{}", woken.id);
    let mut store = h.ctx.store.lock().await;
    assert!(store.kv_get(&key).unwrap().is_some());
    store.kv_delete(&key).unwrap();
}

#[tokio::test]
async fn an_untallied_review_keeps_the_issuing_rule_when_the_resume_spawn_is_missing() {
    let h = Harness::new().await;
    let item = reviewed_item(&h, ReviewLevel::Standard).await;
    let first = h.running().await.remove(0);
    let rule = archon_pipeline::child_brief::INSPECTION_RULE;
    assert!(h.backend.requests()[0].instructions.contains(rule));
    let workspace = h.run(&item.id).await.workspace;
    let base = git(&workspace, &["rev-parse", "HEAD"]);
    let built = change(&workspace);
    let woken = wake(&h, &first).await;
    assert_eq!(read_tally(&h, &woken).await["earlier"], json!([]));
    let reviewer = h.backend.delegate(&lead_agent(&woken), REVIEW_MODEL);
    let cold = retry_failed_lead(&h, &item, &woken).await;
    forget_resume_spawn(&h, &woken).await;

    h.backend.complete_delegated(
        &reviewer,
        json!({"verdict": "fail", "head": built["commit"], "base": base,
            "findings": [missing_completion_label()]}),
    );
    let told = refusal(precheck(&h, &cold, built).await);
    assert!(
        told.contains(&format!("Open blocking finding IDs: {reviewer}:1.")),
        "{told}"
    );
}

#[tokio::test]
async fn an_untallied_review_keeps_delta_scope_when_the_resume_spawn_is_missing() {
    let h = Harness::new().await;
    let item = reviewed_item(&h, ReviewLevel::Standard).await;
    let first = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let base = git(&workspace, &["rev-parse", "HEAD"]);
    let original = change(&workspace);
    let whole = reporter(
        &h,
        &first,
        json!({"verdict": "pass", "head": original["commit"], "base": base, "findings": []}),
    );
    handle(&h, &whole).await;
    let woken = wake(&h, &first).await;
    let whole = whole.agent.unwrap();
    assert_eq!(read_tally(&h, &woken).await["earlier"], json!([whole]));
    let late = h.backend.delegate(&lead_agent(&woken), REVIEW_MODEL);
    let delivered = change(&workspace);
    let cold = retry_failed_lead(&h, &item, &woken).await;
    forget_resume_spawn(&h, &woken).await;

    let mut finding = pre_existing_completion_label(&original, &delivered);
    finding["probe"] =
        json!({"command": "head -n 1 change.txt", "expected": "complete", "observed": "a change"});
    finish_untallied_review(
        &h,
        &late,
        json!({"verdict": "fail", "head": delivered["commit"], "base": original["commit"],
            "findings": [finding]}),
    );
    let told = refusal(precheck(&h, &cold, delivered).await);
    let (_, names) = offered(&told);
    assert_eq!(names, [whole.to_string(), late.to_string()]);
}

#[tokio::test]
async fn an_untallied_delta_cannot_explicitly_confirm_another_reviewers_blocker() {
    untallied_delta_cannot_confirm_a_blocker(true).await;
}

#[tokio::test]
async fn an_untallied_delta_cannot_be_inferred_to_confirm_another_reviewers_blocker() {
    untallied_delta_cannot_confirm_a_blocker(false).await;
}

async fn untallied_delta_cannot_confirm_a_blocker(explicit: bool) {
    let h = Harness::new().await;
    let item = reviewed_item(&h, ReviewLevel::Standard).await;
    let first = h.running().await.remove(0);
    let lead = lead_agent(&first);
    let workspace = h.run(&item.id).await.workspace;
    let base = git(&workspace, &["rev-parse", "HEAD"]);
    let original = change(&workspace);
    let failed = reporter(
        &h,
        &first,
        json!({"verdict": "fail", "head": original["commit"], "base": base,
                "findings": [missing_completion_label()]}),
    );
    handle(&h, &failed).await;
    let failed = failed.agent.unwrap();
    let finding = format!("{failed}:1");
    let tally = read_tally(&h, &first).await;
    assert_eq!(tally["fails"][0]["agent"], json!(failed));
    std::fs::write(workspace.join("change.txt"), "complete\n").unwrap();
    git(&workspace, &["add", "change.txt"]);
    let mut commit = vec!["commit", "-qm", "Complete the first entry"];
    let trailer = format!("Review-Fix: {finding}");
    if !explicit {
        commit.extend(["-m", &trailer]);
    }
    git(&workspace, &commit);
    let fixed = unshipped(&workspace);
    let late = h.backend.delegate(&lead, REVIEW_MODEL);
    let cold = retry_failed_lead(&h, &item, &first).await;
    let mut pass = json!({"verdict": "pass", "head": fixed["commit"],
            "base": original["commit"], "findings": []});
    if explicit {
        pass["resolved_findings"] = json!([finding]);
    }
    finish_untallied_review(&h, &late, pass);

    let told = refusal(precheck(&h, &cold, fixed).await);
    assert!(told.contains(&finding), "explicit={explicit}: {told}");
    assert!(!told.contains("Set `structured.review` to `"), "{told}");
}

#[tokio::test]
async fn an_untallied_review_cannot_inherit_a_younger_reviewers_base_after_a_wake() {
    let h = Harness::new().await;
    let item = reviewed_item(&h, ReviewLevel::Standard).await;
    let first = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let base = git(&workspace, &["rev-parse", "HEAD"]);
    let original = change(&workspace);
    let older = h.backend.delegate(&lead_agent(&first), REVIEW_MODEL);
    let younger = reporter(
        &h,
        &first,
        json!({"verdict": "pass", "head": original["commit"], "base": base, "findings": []}),
    );
    handle(&h, &younger).await;
    let delivered = change(&workspace);
    finish_untallied_review(
        &h,
        &older,
        json!({"verdict": "fail", "head": delivered["commit"], "base": original["commit"],
            "findings": [pre_existing_completion_label(&original, &delivered)]}),
    );
    let woken = wake(&h, &first).await;
    let tally = read_tally(&h, &woken).await;
    assert_eq!(tally["earlier"], json!([older, younger.agent.unwrap()]));
    let cold = retry_failed_lead(&h, &item, &woken).await;
    let told = refusal(precheck(&h, &cold, delivered).await);
    assert!(
        told.contains(&format!("Open blocking finding IDs: {older}:1.")),
        "{told}"
    );
}

/// What Archon logs each time the carried reads it judged make a review.
const STANDS: &str = "earlier leads' reviews stand for an unchanged head";

/// A log writer that moves `workspace` back to the commit `to` when [`STANDS`] is logged
/// while `armed`: once, as the move disarms it.
struct MoveBack {
    workspace: PathBuf,
    to: String,
    armed: Arc<AtomicBool>,
}

impl std::io::Write for MoveBack {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        let stands = String::from_utf8_lossy(line).contains(STANDS);
        if stands && self.armed.swap(false, Ordering::SeqCst) {
            git(&self.workspace, &["reset", "--quiet", "--hard", &self.to]);
        }
        Ok(line.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Hears this thread's logs while the guard lives. Once the flag is set, the next judgement
/// of the carried reads moves `workspace` back to `to`, before a record's names are judged.
fn moving_back_once_armed(
    workspace: &Path,
    to: &str,
) -> (tracing::subscriber::DefaultGuard, Arc<AtomicBool>) {
    let armed = Arc::new(AtomicBool::new(false));
    let (workspace, to, flag) = (workspace.to_owned(), to.to_owned(), Arc::clone(&armed));
    let writer = move || MoveBack {
        workspace: workspace.clone(),
        to: to.clone(),
        armed: Arc::clone(&flag),
    };
    let logged = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(writer);
    (tracing::subscriber::set_default(logged.finish()), armed)
}

/// Move the worktree between checking the carried history and building its correction.
async fn refusal_while_head_moves(
    h: &Harness,
    cold: &StageRun,
    record: &Value,
    workspace: &Path,
    to: &str,
) -> (String, String) {
    let initial = git(workspace, &["rev-parse", "HEAD"]);
    assert_ne!(initial, to, "two distinct heads");
    let (heard, armed) = moving_back_once_armed(workspace, to);
    // Register the callsite before rebuilding its interest for this thread's subscriber.
    let first = refusal(precheck(h, cold, record.clone()).await);
    assert!(first.contains(&initial), "{first}");
    assert_eq!(git(workspace, &["rev-parse", "HEAD"]), initial, "unarmed");
    tracing::callsite::rebuild_interest_cache();
    armed.store(true, Ordering::SeqCst);
    let told = refusal(precheck(h, cold, record.clone()).await);
    drop(heard);
    assert_eq!(git(workspace, &["rev-parse", "HEAD"]), to, "{told}");
    (first, told)
}

/// The review a refusal tells the lead to record, and the reviewers it names.
fn offered(told: &str) -> (Value, Vec<String>) {
    let (_, rest) = told
        .split_once("Set `structured.review` to `")
        .unwrap_or_else(|| panic!("no review is offered: {told}"));
    let (review, _) = rest.split_once('`').expect("the offered review ends");
    let review: Value = serde_json::from_str(review).unwrap_or_else(|e| panic!("{e}: {review}"));
    assert_eq!(review["verdict"], "pass", "{told}");
    let names = serde_json::from_value(review["reviewers"].clone()).expect("reviewer names");
    (review, names)
}

/// The cold lead's record for the unchanged head, naming `reviewers`.
async fn naming(h: &Harness, cold: &StageRun, reviewers: &[AetherAgentId]) -> Value {
    let workspace = h.ctx.store.lock().await.run(&cold.run).unwrap().workspace;
    let mut named = unshipped(&workspace);
    named["review"] = pass_by(reviewers)["review"].clone();
    named
}

/// The reviewers the stored `stage` records its review by.
async fn recorded(h: &Harness, stage: &StageRun) -> Vec<String> {
    let stored = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    let review = stored.structured.expect("a settled record")["review"].clone();
    serde_json::from_value(review["reviewer_agents"].clone())
        .unwrap_or_else(|e| panic!("{e}: {review}"))
}

/// Three reviewers passed the first head and one alone passed the fix after it. A record
/// naming the three names no reader of the final head: it is refused and told all four.
#[tokio::test]
async fn a_record_leaving_out_the_only_reader_of_the_final_head_is_refused() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, earlier, last) = cold_after_a_fix_one_reviewer_read(&h, 3).await;
    let mut short = naming(&h, &cold, &earlier).await;

    let told = refusal(precheck(&h, &cold, short.clone()).await);
    assert!(
        told.contains("do not identify the verified review"),
        "{told}"
    );
    let (review, names) = offered(&told);
    assert_eq!(names.len(), 4, "every reader fits a record: {told}");
    assert!(names.iter().any(|name| name == last.as_str()), "{told}");

    short["review"] = review;
    let accepted = precheck(&h, &cold, short.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, short).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let by = recorded(&h, &cold).await;
    assert!(by.iter().any(|name| name == last.as_str()), "{by:?}");
}

/// The record that leaves out the final head's reader is refused at settlement too:
/// a lead that skips the precheck ships nothing on it.
#[tokio::test]
async fn a_settled_record_leaving_out_the_final_head_s_reader_ships_nothing() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, earlier, last) = cold_after_a_fix_one_reviewer_read(&h, 3).await;
    let short = naming(&h, &cold, &earlier).await;
    settle(&h, SUMMARY, short).await;

    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Succeeded { .. }),
        "a pass no named reviewer made of the head never ships: {state:?}"
    );
    let stored = h.ctx.store.lock().await.stage_run(&cold.id).unwrap();
    let review = stored.structured.map(|record| record["review"].clone());
    let unverified = review.is_none_or(|review| review.get("reviewer_agents").is_none());
    assert!(unverified, "no review is recorded without {last}");
}

/// Thirteen reviewers read the change, one more than a record names. A record naming
/// all of them is refused for the limit and told twelve that make the pass alone.
#[tokio::test]
async fn a_record_naming_more_carried_reviewers_than_it_holds_is_told_which_to_name() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, earlier, last) = cold_after_a_fix_one_reviewer_read(&h, MAX_NAMED_REVIEWERS).await;
    let all: Vec<AetherAgentId> = earlier.iter().cloned().chain([last.clone()]).collect();
    let mut long = naming(&h, &cold, &all).await;

    let told = refusal(precheck(&h, &cold, long.clone()).await);
    assert!(told.contains("it names 13 reviewers"), "{told}");
    assert!(told.contains("at most 12"), "{told}");
    let (review, names) = offered(&told);
    assert_eq!(names.len(), MAX_NAMED_REVIEWERS, "{told}");
    assert!(names.iter().any(|name| name == last.as_str()), "{told}");

    long["review"] = review;
    let accepted = precheck(&h, &cold, long.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, long).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

/// With thirteen readers, the one of the final head sorts last. A record claiming no
/// review is offered twelve with that reader among them, and that offer is accepted.
#[tokio::test]
async fn a_record_claiming_no_review_is_offered_a_set_that_reads_the_final_head() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, earlier, last) = cold_after_a_fix_one_reviewer_read(&h, MAX_NAMED_REVIEWERS).await;
    let mut unreviewed = naming(&h, &cold, &[]).await;
    unreviewed.as_object_mut().unwrap().remove("review");

    let told = refusal(precheck(&h, &cold, unreviewed.clone()).await);
    assert!(told.contains("the record claims no review"), "{told}");
    let (review, names) = offered(&told);
    assert_eq!(names.len(), MAX_NAMED_REVIEWERS, "{told}");
    assert_eq!(names[0], last.as_str(), "the head's reader leads: {told}");
    let left_out = earlier
        .iter()
        .filter(|one| !names.contains(&one.to_string()));
    assert_eq!(
        left_out.count(),
        1,
        "one earlier reader is left out: {told}"
    );

    unreviewed["review"] = json!(review);
    let accepted = precheck(&h, &cold, unreviewed.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, unreviewed).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let by = recorded(&h, &cold).await;
    assert!(by.iter().any(|name| name == last.as_str()), "{by:?}");
}

/// Three reviewers passed the head whole, a fourth failed it with a blocker, and a fifth
/// passed a commit since amended away. A record naming the three sets no fail aside.
#[tokio::test]
async fn a_record_leaving_out_a_standing_fail_is_refused_beside_an_amended_away_read() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, passing, failed) = cold_after_an_amend_and_a_standing_fail(&h, 3).await;
    let short = naming(&h, &cold, &passing).await;

    let told = refusal(precheck(&h, &cold, short.clone()).await);
    let stands = format!("{failed} failed the change");
    assert!(told.contains(&stands), "the fail left out stands: {told}");
    let offers = told.contains("Set `structured.review` to");
    assert!(!offers, "no names make a review of a failed head: {told}");

    settle(&h, SUMMARY, short).await;
    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Succeeded { .. }),
        "a head a reviewer failed never ships: {state:?}"
    );
    let stored = h.ctx.store.lock().await.stage_run(&cold.id).unwrap();
    let review = stored.structured.map(|record| record["review"].clone());
    let unverified = review.is_none_or(|review| review.get("reviewer_agents").is_none());
    assert!(unverified, "no review is recorded past {failed}");
}

/// Three reviewers passed a head whole, twelve passed the fix after it as a delta, and one
/// passed a commit since amended away. The offered twelve keep the whole-change readers the
/// deltas start from, so the offer makes the review alone and is accepted.
#[tokio::test]
async fn an_offer_cut_to_a_record_s_limit_keeps_the_reads_the_head_s_pass_starts_from() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let read = (3, MAX_NAMED_REVIEWERS);
    let (cold, anchors, readers) = cold_after_an_amend_and_a_fix_many_read(&h, read).await;
    let mut unreviewed = naming(&h, &cold, &[]).await;
    unreviewed.as_object_mut().unwrap().remove("review");

    let told = refusal(precheck(&h, &cold, unreviewed.clone()).await);
    let (review, names) = offered(&told);
    assert_eq!(names.len(), MAX_NAMED_REVIEWERS, "{told}");
    let named = |agent: &AetherAgentId| names.iter().any(|name| name == agent.as_str());
    assert!(readers.iter().any(named), "a reader of the head: {told}");
    assert!(
        anchors.iter().all(named),
        "every whole-change reader: {told}"
    );

    unreviewed["review"] = json!(review);
    let accepted = precheck(&h, &cold, unreviewed.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, unreviewed).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let by = recorded(&h, &cold).await;
    assert!(
        anchors.iter().all(|one| by.contains(&one.to_string())),
        "{by:?}"
    );
}

/// One reviewer passed a head whole and eleven the fix after it as a delta; two more read
/// the fix from the merge base, a whole-change read that names a base, and their IDs sort
/// last. Beside a pass since amended away, the level's three whole-change readers lead the
/// offer, which is accepted.
#[tokio::test]
async fn an_offer_counts_a_read_from_the_merge_base_as_a_whole_change_one() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, whole) = cold_after_reads_of_a_fix_from_the_merge_base(&h).await;
    let mut unreviewed = naming(&h, &cold, &[]).await;
    unreviewed.as_object_mut().unwrap().remove("review");

    let told = refusal(precheck(&h, &cold, unreviewed.clone()).await);
    let (review, names) = offered(&told);
    assert_eq!(names.len(), MAX_NAMED_REVIEWERS, "{told}");
    let named = |agent: &AetherAgentId| names.iter().any(|name| name == agent.as_str());
    assert!(whole.iter().all(named), "every whole-change reader: {told}");
    let from_fork = whole[1..].iter().any(|one| names[0] == one.as_str());
    assert!(from_fork, "a whole pass of the head leads: {told}");

    unreviewed["review"] = json!(review);
    let accepted = precheck(&h, &cold, unreviewed.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, unreviewed).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let by = recorded(&h, &cold).await;
    assert!(
        whole.iter().all(|one| by.contains(&one.to_string())),
        "{by:?}"
    );
}

/// Beside a pass since amended away, ten reviewers passed a head whole and one failed it
/// with a blocker; of the fix, one read the whole change and one the delta, which alone
/// says the blocker is resolved and ranks last. The offered twelve name no fail without
/// its answer: the offer makes the review alone and is accepted.
#[tokio::test]
async fn an_offer_cut_to_a_record_s_limit_names_no_fail_without_its_only_answer() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, failed, answer) = cold_after_an_amend_and_a_fail_one_delta_answered(&h).await;
    let mut unreviewed = naming(&h, &cold, &[]).await;
    unreviewed.as_object_mut().unwrap().remove("review");

    let told = refusal(precheck(&h, &cold, unreviewed.clone()).await);
    let (review, names) = offered(&told);
    assert_eq!(names.len(), MAX_NAMED_REVIEWERS, "{told}");
    let named = |agent: &AetherAgentId| names.iter().any(|name| name == agent.as_str());
    assert!(
        named(&answer) || !named(&failed),
        "a fail is named only beside its answer: {told}"
    );

    unreviewed["review"] = json!(review);
    let accepted = precheck(&h, &cold, unreviewed.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, unreviewed).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

#[tokio::test]
async fn precheck_finds_a_bounded_review_after_a_greedy_choice_runs_out_of_names() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, failed, final_reader) = cold_after_separately_answered_blockers(&h).await;
    let mut proposed = naming(&h, &cold, &[]).await;
    proposed.as_object_mut().unwrap().remove("review");

    let told = refusal(precheck(&h, &cold, proposed.clone()).await);
    let (review, names) = offered(&told);
    assert!(names.len() <= MAX_NAMED_REVIEWERS, "{told}");
    assert!(names.contains(&final_reader.to_string()), "{told}");
    assert!(
        !names.contains(&failed.to_string()),
        "its answers alone fill a record: {told}"
    );

    proposed["review"] = review;
    let accepted = precheck(&h, &cold, proposed.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, proposed).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

/// Beside a pass since amended away, twelve fixes were each read from the commit before,
/// and a last reviewer read the final head from the first head, which three passed whole.
/// The offer leads with that short way to the head and keeps the three whole-change
/// readers, where the line of twelve deltas alone would fill a record and anchor nothing.
#[tokio::test]
async fn an_offer_cut_to_a_record_s_limit_takes_the_shortest_way_from_the_head_s_passes() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let fixes = MAX_NAMED_REVIEWERS;
    let (cold, together) = cold_after_fixes_one_reviewer_also_read_together(&h, fixes).await;
    let mut unreviewed = naming(&h, &cold, &[]).await;
    unreviewed.as_object_mut().unwrap().remove("review");

    let told = refusal(precheck(&h, &cold, unreviewed.clone()).await);
    let (review, names) = offered(&told);
    assert_eq!(names.len(), MAX_NAMED_REVIEWERS, "{told}");
    assert_eq!(names[0], together.as_str(), "the short way leads: {told}");

    unreviewed["review"] = json!(review);
    let accepted = precheck(&h, &cold, unreviewed.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, unreviewed).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let by = recorded(&h, &cold).await;
    assert!(by.iter().any(|name| name == together.as_str()), "{by:?}");
}

/// Three reviewers passed the first head whole and a fourth failed it; a fifth passed the
/// next commit, which changes no file, so the record's tree tells the two heads apart no
/// more. The worktree moves back once the whole history is judged: the three names are
/// still judged at the head the history was, which none of them read.
#[tokio::test]
async fn names_are_judged_at_the_head_the_history_was_judged_at_though_the_worktree_moved() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let (cold, passing, first) = cold_after_a_fail_the_next_commit_s_reader_answered(&h).await;
    let short = naming(&h, &cold, &passing).await;
    let workspace = h.ctx.store.lock().await.run(&cold.run).unwrap().workspace;
    let judged = git(&workspace, &["rev-parse", "HEAD"]);
    assert_ne!(judged, first, "the history is judged past the fail");

    let (unmoved, told) = refusal_while_head_moves(&h, &cold, &short, &workspace, &first).await;
    let at = format!("do not identify the verified review at {judged}");
    assert!(unmoved.contains(&at), "the names make no review: {unmoved}");
    assert!(told.contains(&at), "the names are judged there too: {told}");
    let (_, names) = offered(&told);
    assert_eq!(names.len(), 5, "the fail and its answer are named: {told}");
    let state = h.state(&item.id).await;
    assert!(!matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

/// Seventeen reviewers read a change whose every fix one read from the commit before, one
/// of them a commit since amended away: no twelve make the review alone. Named, that one
/// lets the readers left out stand beside, so the offer names it, counting for nothing.
#[tokio::test]
async fn an_offer_cut_to_a_record_s_limit_names_an_amended_away_reader_to_keep_the_rest_beside() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let cold = cold_after_fixes_each_read_from_the_one_before(&h, 13, 1).await;
    let mut unreviewed = naming(&h, &cold, &[]).await;
    unreviewed.as_object_mut().unwrap().remove("review");

    let told = refusal(precheck(&h, &cold, unreviewed.clone()).await);
    let (review, names) = offered(&told);
    assert_eq!(names.len(), MAX_NAMED_REVIEWERS, "{told}");

    unreviewed["review"] = json!(review);
    let accepted = precheck(&h, &cold, unreviewed.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, unreviewed).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let by = recorded(&h, &cold).await;
    let uncounted: Vec<&String> = names.iter().filter(|name| !by.contains(name)).collect();
    let amended_away = names.last().expect("the offer names reviewers");
    assert_eq!(uncounted, [amended_away], "it is named last: {by:?}");
}

/// Twenty-eight reviewers read a change whose every fix one read from the commit before,
/// twelve of them a commit since amended away: no twelve make the review, alone or beside
/// the rest. At a level owing one review, one new whole-change review of the head makes
/// it, as the refusal says, and the record naming it is accepted.
#[tokio::test]
async fn a_review_no_record_names_is_told_the_one_new_read_that_settles_it() {
    let h = Harness::new().await;
    let item = reviewed_item(&h, ReviewLevel::Standard).await;
    let cold = cold_after_fixes_each_read_from_the_one_before(&h, 13, 12).await;
    let mut unreviewed = naming(&h, &cold, &[]).await;
    unreviewed.as_object_mut().unwrap().remove("review");

    let workspace = h.ctx.store.lock().await.run(&cold.run).unwrap().workspace;
    let judged = unreviewed["commit"].as_str().expect("the shipped commit");
    let previous = git(&workspace, &["rev-parse", "HEAD^"]);
    let (_, told) = refusal_while_head_moves(&h, &cold, &unreviewed, &workspace, &previous).await;
    assert!(
        told.contains(&format!(" {judged}`")),
        "review the judged diff: {told}"
    );
    git(&workspace, &["reset", "--quiet", "--hard", judged]);
    assert!(told.contains("of them to name that make it"), "{told}");
    assert!(
        told.contains("For one whole-change review of this head"),
        "{told}"
    );
    let own = [h.backend.delegate(&lead_agent(&cold), REVIEW_MODEL)];
    let head = unreviewed["commit"].clone();
    let pass = json!({"verdict": "pass", "head": head, "findings": []});
    h.backend.complete_delegated(&own[0], pass);
    unreviewed["review"] = pass_by(&own)["review"].clone();
    let accepted = precheck(&h, &cold, unreviewed.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, unreviewed).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

/// The same change at a level owing three: the amended-away passes leave a new lead's review
/// no carried read to count, so the refusal asks for three and one new read alone is refused.
#[tokio::test]
async fn a_review_no_record_names_beside_an_amended_away_read_is_told_the_level_s_reads() {
    let h = Harness::new().await;
    let item = strict_item(&h).await;
    let cold = cold_after_fixes_each_read_from_the_one_before(&h, 13, 12).await;
    let mut unreviewed = naming(&h, &cold, &[]).await;
    unreviewed.as_object_mut().unwrap().remove("review");

    let told = refusal(precheck(&h, &cold, unreviewed.clone()).await);
    assert!(told.contains("of them to name that make it"), "{told}");
    assert!(
        told.contains("For 3 whole-change review(s) of this head"),
        "{told}"
    );
    let pass = json!({"verdict": "pass", "head": unreviewed["commit"], "findings": []});
    let mut own = vec![h.backend.delegate(&lead_agent(&cold), REVIEW_MODEL)];
    h.backend.complete_delegated(&own[0], pass.clone());
    unreviewed["review"] = pass_by(&own)["review"].clone();
    let one = refusal(precheck(&h, &cold, unreviewed.clone()).await);
    assert!(one.contains("review level needs 3"), "{one}");
    // The lead's other reads would stand beside the one it names: they run after the refusal.
    for _ in 0..2 {
        own.push(h.backend.delegate(&lead_agent(&cold), REVIEW_MODEL));
        h.backend
            .complete_delegated(&own[own.len() - 1], pass.clone());
    }
    unreviewed["review"] = pass_by(&own)["review"].clone();
    let accepted = precheck(&h, &cold, unreviewed.clone()).await;
    assert!(matches!(accepted, Ok(Reply::Ok)), "{accepted:?}");
    settle(&h, SUMMARY, unreviewed).await;
    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}
