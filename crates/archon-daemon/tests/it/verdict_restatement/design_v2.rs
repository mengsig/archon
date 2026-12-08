//! Review design v2 on an adaptive lead, end to end: every completed verdict counts,
//! Archon cancels no reviewer the lead delegates within its rounds, a check round blocks
//! only on the lines its fix commits changed, and a review that cannot complete ships the
//! finished work as a draft instead of failing the stage.

use archon_core::aether_ids::AetherAgentId;
use archon_core::protocol::{Reply, RepoPatch, RepoRef, Request};
use archon_core::queue::QueueState;
use archon_core::repo::ShipMode;
use archon_core::run::{StageOutcome, StageRun};
use serde_json::{Value, json};

use super::only_running;
use super::records::{precheck, refusal};
use super::task_result::{
    asked_for_replacement, completes, spawned, unreadable, watched, whole_pass,
};
use crate::common::delivery::{FakeGh, blocker, change, pass_by, record};
use crate::common::{Harness, REPO_NAME, git};
use crate::executor::adaptive_item;
use crate::operator_merge::{merges, request_merge};

/// The lead's workspace and the merge base its whole-change readers start from.
async fn workspace_of(h: &Harness, lead: &StageRun) -> (std::path::PathBuf, String) {
    let workspace = h.ctx.store.lock().await.run(&lead.run).unwrap().workspace;
    let base = git(&h.repo, &["rev-parse", "main"]);
    assert!(workspace.is_dir() && base.len() == 40);
    (workspace, base)
}

/// Round one fails at the change's head on evidenced blockers, `others` after the first; the
/// lead commits the first one's fix. The first reviewer, that blocker's ID, the reviewed
/// head and the fixed delivery.
async fn failed_then_fixed(
    h: &Harness,
    lead: &StageRun,
    others: &[Value],
) -> (AetherAgentId, String, Value, Value) {
    let (workspace, base) = workspace_of(h, lead).await;
    let reviewed = change(&workspace)["commit"].clone();
    let first = spawned(h, lead, 10).await;
    let mut findings = vec![blocker("retry loses pending writes")];
    findings.extend_from_slice(others);
    let failed = StageOutcome::Completed {
        summary: "VERDICT: FAIL".into(),
        structured: Some(json!({"verdict":"fail","head":reviewed,"base":base,"findings":findings})),
    };
    completes(h, lead, &first, failed).await;
    let id = format!("{first}:1");
    std::fs::write(workspace.join("change.txt"), "preserve pending writes\n").unwrap();
    git(&workspace, &["add", "change.txt"]);
    let trailer = format!("Review-Fix: {id}");
    git(
        &workspace,
        &["commit", "-qm", "Keep pending writes", "-m", &trailer],
    );
    let delivery = record(&workspace);
    assert_ne!(delivery["commit"], reviewed, "the fix is a new head");
    (first, id, reviewed, delivery)
}

/// A check reviewer's fail of the fix commits that resolves `id` and raises `finding`.
fn check_fail(id: &str, (head, base): (&Value, &Value), finding: Value) -> StageOutcome {
    let resolved = json!([{"id": id, "head": head, "evidence": "change.txt keeps the write"}]);
    StageOutcome::Completed {
        summary: "VERDICT: FAIL".into(),
        structured: Some(json!({
            "verdict": "fail", "head": head, "base": base,
            "findings": [finding], "resolved_findings": resolved,
        })),
    }
}

/// Failure 2: round one may run more reviewers than the level's minimum. Archon cancels
/// none of them, and every pass counts.
#[tokio::test]
async fn round_one_reviewers_beyond_the_minimum_run_and_count() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let fake = watched(&h).await;
    let (workspace, base) = workspace_of(&h, &lead).await;
    let delivery = change(&workspace);
    let mut readers = Vec::new();
    for seq in 10..13 {
        readers.push(spawned(&h, &lead, seq).await);
    }
    for reader in &readers {
        completes(&h, &lead, reader, whole_pass(&delivery["commit"], &base)).await;
    }
    let cancels = fake.received_named("cancel");
    assert!(
        cancels.is_empty(),
        "no round-one reviewer is cancelled: {cancels:?}"
    );
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(&readers)["review"].clone();
    let reply = precheck(&h, &lead, proposed).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
}

/// FAIL, fix, then a check reviewer of the fix commits: a new blocker outside the lines the
/// fix changed becomes a follow-up, so the check passes; one on a changed line blocks. An ID
/// no earlier round listed does not exempt a blocker outside the fix.
#[tokio::test]
async fn a_check_round_blocks_only_on_lines_its_fix_commits_changed() {
    let cases = [
        ("src/other.rs", 3, None, false),
        ("src/other.rs", 3, Some("agt_other:42"), false),
        ("change.txt", 1, None, true),
    ];
    for (path, line, invented, blocks) in cases {
        let h = Harness::new().await;
        adaptive_item(&h).await;
        let lead = only_running(&h, "build").await;
        let _aether = watched(&h).await;
        let (first, id, reviewed, delivery) = failed_then_fixed(&h, &lead, &[]).await;
        let mut finding = blocker("a new defect");
        finding["path"] = path.into();
        finding["line"] = line.into();
        if let Some(invented) = invented {
            finding["id"] = invented.into();
        }
        let check = spawned(&h, &lead, 11).await;
        let read = check_fail(&id, (&delivery["commit"], &reviewed), finding);
        completes(&h, &lead, &check, read).await;
        let mut proposed = delivery.clone();
        proposed["review"] = pass_by(&[first, check.clone()])["review"].clone();
        let reply = precheck(&h, &lead, proposed).await;
        match blocks {
            true => {
                let why = refusal(reply);
                let open = format!("Open blocking finding IDs: {check}:1");
                assert!(why.contains(&open), "{path}:{line}: {why}");
            }
            false => assert!(matches!(reply, Ok(Reply::Ok)), "{path}:{line}: {reply:?}"),
        }
    }
}

/// A whole re-read at a later head, based at the merge base, is round-one coverage and not a
/// check round: its blocker off the lines changed since the earlier pass still blocks.
#[tokio::test]
async fn a_whole_reread_at_a_later_head_is_not_confined_to_the_fix() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let _aether = watched(&h).await;
    let (workspace, base) = workspace_of(&h, &lead).await;
    let first_head = change(&workspace)["commit"].clone();
    let first = spawned(&h, &lead, 10).await;
    completes(&h, &lead, &first, whole_pass(&first_head, &base)).await;
    let delivery = change(&workspace);
    assert_ne!(
        delivery["commit"], first_head,
        "added scope is a later head"
    );
    let mut finding = blocker("a documented requirement is missing");
    finding["path"] = "src/other.rs".into();
    finding["line"] = 3.into();
    let reread = spawned(&h, &lead, 11).await;
    let failed = StageOutcome::Completed {
        summary: "VERDICT: FAIL".into(),
        structured: Some(json!({
            "verdict": "fail", "head": delivery["commit"], "base": base, "findings": [finding],
        })),
    };
    completes(&h, &lead, &reread, failed).await;
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(&[first, reread.clone()])["review"].clone();
    let why = refusal(precheck(&h, &lead, proposed).await);
    let open = format!("Open blocking finding IDs: {reread}:1");
    assert!(why.contains(&open), "a whole read's blocker stands: {why}");
}

/// Failure 4: round one fails, the lead fixes it, and the check reviewer and its one
/// replacement both return no readable verdict. Archon cancels neither, tells the lead to
/// complete rather than fail, and ships the fixed head as a draft listing the open review.
#[tokio::test]
async fn an_unreadable_check_and_replacement_ship_the_fix_as_a_draft() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = adaptive_item(&h).await;
    let id = unreadable_check_settled(&h).await;
    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Failed { .. }),
        "never failed: {state:?}"
    );
    assert!(gh.is_draft(1), "the finished work ships as a draft");
    let body = gh.pr_labels(1).1;
    assert!(
        body.contains("Review incomplete") && body.contains(&id),
        "{body}"
    );
    assert!(h.running().await.is_empty(), "no fix round follows");
}

/// Failure 4 under `ship = local`: the incomplete review keeps the branch and refuses its
/// merge, the local form of a draft, instead of failing the item.
#[tokio::test]
async fn an_unreadable_check_and_replacement_keep_a_local_branch_unmerged() {
    let h = Harness::new().await;
    let local = RepoPatch {
        ship: Some(ShipMode::Local),
        grant_merge: Some(true),
        ..RepoPatch::default()
    };
    let update = Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch: local,
    };
    h.cli(update).await.expect("ship = local");
    let item = adaptive_item(&h).await;
    unreadable_check_settled(&h).await;
    let state = h.state(&item.id).await;
    assert!(
        matches!(state, QueueState::Succeeded { .. }),
        "never failed: {state:?}"
    );
    let error = h.orchestrator(request_merge(&item)).await.unwrap_err();
    assert!(error.to_string().contains("incomplete review"), "{error}");
    assert!(
        merges(&h, &item).await.is_empty(),
        "the branch stays unmerged"
    );
}

/// Round one fails and the lead fixes it; the check reviewer and its one replacement both
/// return no readable verdict. Archon cancels neither, tells the lead to complete rather
/// than fail, accepts the record and settles it. The fixed blocker's ID.
async fn unreadable_check_settled(h: &Harness) -> String {
    let lead = only_running(h, "build").await;
    let fake = watched(h).await;
    let (first, id, _, delivery) = failed_then_fixed(h, &lead, &[]).await;
    let check = spawned(h, &lead, 11).await;
    completes(h, &lead, &check, unreadable(&delivery["commit"])).await;
    let replacement = spawned(h, &lead, 12).await;
    completes(h, &lead, &replacement, unreadable(&delivery["commit"])).await;
    let asked = asked_for_replacement(h);
    let stop = asked.iter().find(|n| n.contains("INFRASTRUCTURE"));
    let stop = stop.unwrap_or_else(|| panic!("the lead learns the review is spent: {asked:?}"));
    assert!(
        stop.contains("Do not call `fail_task`") && stop.contains("draft"),
        "{stop}"
    );
    let cancels = fake.received_named("cancel");
    assert!(cancels.is_empty(), "requested reviewers run: {cancels:?}");
    let mut shipped = delivery.clone();
    shipped["review"] = pass_by(std::slice::from_ref(&first))["review"].clone();
    let reply = precheck(h, &lead, shipped.clone()).await;
    assert!(
        matches!(reply, Ok(Reply::Ok)),
        "the record is accepted: {reply:?}"
    );
    let outcome = StageOutcome::Completed {
        summary: "Fixed it".into(),
        structured: Some(shipped),
    };
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    id
}

/// The lead's frozen list: a round-one blocker it records under `review.follow_ups` is a
/// follow-up, so the change ships without a fix round; one it leaves off still blocks.
#[tokio::test]
async fn a_round_one_blocker_the_lead_defers_is_a_follow_up() {
    for deferred in [true, false] {
        let h = Harness::new().await;
        adaptive_item(&h).await;
        let lead = only_running(&h, "build").await;
        let _aether = watched(&h).await;
        let (workspace, base) = workspace_of(&h, &lead).await;
        let delivery = change(&workspace);
        let first = spawned(&h, &lead, 10).await;
        let findings = json!([blocker("an edge case worth a follow-up")]);
        let failed = StageOutcome::Completed {
            summary: "VERDICT: FAIL".into(),
            structured: Some(json!({
                "verdict": "fail", "head": delivery["commit"], "base": base, "findings": findings,
            })),
        };
        completes(&h, &lead, &first, failed).await;
        let mut proposed = delivery.clone();
        proposed["review"] = pass_by(std::slice::from_ref(&first))["review"].clone();
        if deferred {
            proposed["review"]["follow_ups"] = json!([format!("{first}:1")]);
        }
        let reply = precheck(&h, &lead, proposed).await;
        assert_eq!(matches!(reply, Ok(Reply::Ok)), deferred, "{reply:?}");
    }
}

/// The list freezes at round one: a check blocker the lead names under `review.follow_ups`
/// after the check failed still blocks the record.
#[tokio::test]
async fn a_lead_cannot_defer_a_check_round_blocker() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let _aether = watched(&h).await;
    let (first, id, reviewed, delivery) = failed_then_fixed(&h, &lead, &[]).await;
    let mut finding = blocker("the fix drops the trailing newline");
    finding["line"] = 1.into();
    let check = spawned(&h, &lead, 11).await;
    let read = check_fail(&id, (&delivery["commit"], &reviewed), finding);
    completes(&h, &lead, &check, read).await;
    let blocker_id = format!("{check}:1");
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(&[first, check.clone()])["review"].clone();
    proposed["review"]["follow_ups"] = json!([blocker_id]);
    let why = refusal(precheck(&h, &lead, proposed).await);
    assert!(
        why.contains(&format!("Open blocking finding IDs: {blocker_id}")),
        "a check blocker cannot be deferred: {why}"
    );
}

/// A finding the lead committed a `Review-Fix` for is fix-now: when the check finds it still
/// open, a later record that is the first to list follow-ups cannot defer it.
#[tokio::test]
async fn a_lead_cannot_defer_a_fix_now_finding_the_check_left_open() {
    let h = Harness::new().await;
    adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let _aether = watched(&h).await;
    let (first, id, reviewed, delivery) = failed_then_fixed(&h, &lead, &[]).await;
    let mut still_open = blocker("retry still loses pending writes");
    still_open["id"] = id.clone().into();
    let check = spawned(&h, &lead, 11).await;
    let read = StageOutcome::Completed {
        summary: "VERDICT: FAIL".into(),
        structured: Some(json!({
            "verdict": "fail", "head": delivery["commit"], "base": reviewed,
            "findings": [still_open],
        })),
    };
    completes(&h, &lead, &check, read).await;
    let mut proposed = delivery.clone();
    proposed["review"] = pass_by(&[first, check])["review"].clone();
    let why = refusal(precheck(&h, &lead, proposed.clone()).await);
    assert!(why.contains("Open blocking finding IDs"), "{why}");
    proposed["review"]["follow_ups"] = json!([id]);
    let why = refusal(precheck(&h, &lead, proposed).await);
    assert!(
        why.contains("Open blocking finding IDs"),
        "a fix-now finding stays one: {why}"
    );
}

/// A round-one blocker the lead deferred stays a follow-up when a check reviewer lists it
/// again under its own ID, on or off the fix's lines, whether the lead froze the list by an
/// early precheck or at ship time: precheck and settlement agree, and the change ships.
#[tokio::test]
async fn a_deferred_round_one_blocker_relisted_by_a_check_stays_a_follow_up() {
    for early in [false, true] {
        for path in ["src/other.rs", "change.txt"] {
            relisted_after_deferral(early, path).await;
        }
    }
}

async fn relisted_after_deferral(early: bool, path: &str) {
    let h = Harness::new().await;
    let _gh = FakeGh::install(&h);
    let item = adaptive_item(&h).await;
    let lead = only_running(&h, "build").await;
    let _aether = watched(&h).await;
    let others = [blocker("slow retry")];
    let (first, fixed, reviewed, delivery) = failed_then_fixed(&h, &lead, &others).await;
    let deferred = format!("{first}:2");
    let mut shipped = delivery.clone();
    shipped["review"] = pass_by(std::slice::from_ref(&first))["review"].clone();
    shipped["review"]["follow_ups"] = json!([deferred]);
    if early {
        // The fix head is still unread, so this precheck refuses, yet it freezes the list.
        let why = refusal(precheck(&h, &lead, shipped.clone()).await);
        assert!(why.contains("passed the branch head"), "{why}");
    }
    let mut relisted = blocker("slow retry");
    relisted["id"] = deferred.clone().into();
    relisted["path"] = path.into();
    let check = spawned(&h, &lead, 11).await;
    let read = check_fail(&fixed, (&delivery["commit"], &reviewed), relisted);
    completes(&h, &lead, &check, read).await;
    shipped["review"]["reviewers"] = pass_by(&[first, check])["review"]["reviewers"].clone();
    for _ in 0..2 {
        let reply = precheck(&h, &lead, shipped.clone()).await;
        assert!(
            matches!(reply, Ok(Reply::Ok)),
            "early {early}, {path}: a deferred finding stays one: {reply:?}"
        );
    }
    let outcome = StageOutcome::Completed {
        summary: "Fixed it".into(),
        structured: Some(shipped),
    };
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert!(
        !matches!(state, QueueState::Failed { .. }),
        "early {early}, {path}: settlement agrees with precheck: {state:?}"
    );
}
