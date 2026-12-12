//! A plain reviewer refused at read time withholds its pass and nothing more:
//! it neither ships a newer head unreviewed nor hides a later reviewer's blocker.

use archon_core::run::{StageOutcome, StageRun};
use archon_daemon::executor::{adaptive_reviewer_slot, reviewer_settled};

use crate::common::delivery::{FakeGh, blocker, change, closure};
use crate::common::{Harness, REVIEW_MODEL};
use crate::executor::adaptive_item;
use crate::review_rounds::{fail, findings_notes, finish, handle, read_tally, reporter};
use serde_json::{Value, json};

const LOW_CAP: &str = "[models]\nmax_effort = \"low\"\n";

/// The only reviewer passed H1 under a cap tightened before the read; the lead
/// ships H2 naming it. The base holds the stale pass; so must the head.
#[tokio::test]
async fn a_refused_pass_on_an_older_head_does_not_ship_the_newer_head() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    let pass = reporter(
        &h,
        &stage,
        json!({"verdict": "pass", "head": h1["commit"], "findings": []}),
    );
    h.repo_config(LOW_CAP);
    handle(&h, &pass).await;
    let h2 = change(&workspace);
    assert_ne!(h1["commit"], h2["commit"]);
    finish(&h, &h2, &[pass.agent.clone().unwrap()]).await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert_eq!(gh.count("pr create"), 0, "{state:?}");
}

/// A refused H1 pass binds a replacement to H1, yet an eligible reviewer's
/// blocking fail on H1→H2 still counts, as it does at the base.
#[tokio::test]
async fn a_refused_pass_does_not_hide_a_later_reviewer_s_blocker() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    let first = reporter(
        &h,
        &stage,
        json!({"verdict": "pass", "head": h1["commit"], "findings": []}),
    );
    h.repo_config(LOW_CAP);
    handle(&h, &first).await;
    assert!(h.backend.notes().iter().any(|(_, note)| {
        note.contains("one fresh reviewer for the same diff")
            && note.contains(h1["commit"].as_str().unwrap())
    }));
    h.repo_config("[models]\nmax_effort = \"high\"\n");
    let h2 = change(&workspace);
    let findings = json!([blocker("corrupts saved output")]);
    let second = fail(&h, &stage, &h2["commit"], Some(&h1["commit"]), findings);
    handle(&h, &second).await;
    let tally = read_tally(&h, &stage).await;
    let fails = tally["fails"].as_array().expect("a fails list");
    assert!(!fails.is_empty(), "{tally}");
    let passes = tally["reports"].as_array().into_iter().flatten();
    assert!(!passes.into_iter().any(|r| r["pass"] == true), "{tally}");
}

async fn unreadable_review(h: &Harness, lead: &StageRun, head: &Value) {
    let parent = lead.aether_agent.as_ref().unwrap();
    let reviewer = h.backend.delegate(parent, REVIEW_MODEL);
    let malformed = StageOutcome::Completed {
        summary: "No verdict was recorded.".into(),
        structured: Some(json!({"head": head})),
    };
    for _ in 0..2 {
        h.backend
            .complete_delegated_with(&reviewer, malformed.clone());
        reviewer_settled(&h.ctx, parent, &reviewer).await.unwrap();
    }
    assert_eq!(h.backend.reopens().len(), 1);
    assert!(h.backend.notes().iter().any(|(to, text)| {
        to == parent
            && text.contains("one fresh reviewer for the same diff")
            && text.contains(head.as_str().unwrap())
    }));
}

#[tokio::test]
async fn a_noncovering_replacement_fail_exhausts_the_slot() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let parent = stage.aether_agent.as_ref().unwrap();
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    let h2 = change(&workspace);
    unreadable_review(&h, &stage, &h2["commit"]).await;
    let bad = fail(
        &h,
        &stage,
        &h1["commit"],
        None,
        json!([blocker("invalid input panics")]),
    );
    handle(&h, &bad).await;

    let third = h.backend.delegate(parent, REVIEW_MODEL);
    let children = h.ctx.backend.descendants(parent).await.unwrap();
    let refusal = adaptive_reviewer_slot(&h.ctx, &stage, parent, &third, &children, 1)
        .await
        .unwrap();
    assert!(
        refusal.is_some_and(
            |reason| reason.contains("the replacement could not supply a review record")
        )
    );
    assert_eq!(read_tally(&h, &stage).await["read"], json!([]));
}

#[tokio::test]
async fn a_noncovering_replacement_fail_cannot_clear_an_earlier_blocker() {
    let h = Harness::new().await;
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    let first = fail(
        &h,
        &stage,
        &h1["commit"],
        None,
        json!([blocker("first bug")]),
    );
    handle(&h, &first).await;
    let r1 = format!("{}:1", first.agent.unwrap());
    let h2 = change(&workspace);
    unreadable_review(&h, &stage, &h2["commit"]).await;
    let h3 = change(&workspace);
    let bad = reporter(
        &h,
        &stage,
        json!({
            "verdict": "fail", "head": h3["commit"], "base": h1["commit"],
        "resolved_findings": [closure(&r1, &h3["commit"])], "findings": [blocker("second bug")],
        }),
    );
    handle(&h, &bad).await;

    let notes = findings_notes(&h);
    assert!(
        notes.last().is_some_and(|note| note.contains(&r1)),
        "{notes:?}"
    );
    let tally = read_tally(&h, &stage).await;
    assert_eq!(tally["fails"].as_array().unwrap().len(), 1, "{tally}");
}

#[tokio::test]
async fn a_covering_replacement_fail_leaves_room_for_the_fix_review() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    unreadable_review(&h, &stage, &h1["commit"]).await;
    let found = fail(
        &h,
        &stage,
        &h1["commit"],
        None,
        json!([blocker("invalid input panics")]),
    );
    handle(&h, &found).await;
    let found = found.agent.unwrap();

    let h2 = change(&workspace);
    let fixed = reporter(
        &h,
        &stage,
        json!({
            "verdict": "pass", "head": h2["commit"], "base": h1["commit"],
        "resolved_findings": [closure(&format!("{found}:1"), &h2["commit"])], "findings": [],
        }),
    );
    handle(&h, &fixed).await;
    let fixed = fixed.agent.unwrap();
    let tally = read_tally(&h, &stage).await;
    assert_eq!(tally["read"], json!([found, fixed]), "{tally}");
    finish(&h, &h2, &[found, fixed]).await;
    h.dispatch().await;
    assert_eq!(gh.count("pr create"), 1, "{:?}", h.state(&item.id).await);
    let saved = h.ctx.store.lock().await.stage_run(&stage.id).unwrap();
    let review = archon_pipeline::review::on_record(saved.structured.as_ref());
    assert!(
        review.is_some_and(|line| line.starts_with("REVIEW: pass")),
        "{saved:?}"
    );
}

/// An eligible H1 blocker survives a reviewer outage when only a refused H2
/// pass resolves it: the outage rescan withholds that pass, as the gate does.
#[tokio::test]
async fn a_refused_pass_resolves_no_blocker_in_an_outage() {
    let h = Harness::new().await;
    let gh = FakeGh::install(&h);
    let item = adaptive_item(&h).await;
    let stage = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    let h1 = change(&workspace);
    let findings = json!([blocker("corrupts saved output")]);
    let first = fail(&h, &stage, &h1["commit"], None, findings);
    let id = format!("{}:1", first.agent.as_ref().unwrap());
    handle(&h, &first).await;
    let h2 = change(&workspace);
    let verdict = json!({
        "verdict": "pass", "head": h2["commit"], "base": h1["commit"],
        "resolved_findings": [closure(&id, &h2["commit"])], "findings": []
    });
    let pass = reporter(&h, &stage, verdict);
    h.repo_config(LOW_CAP);
    handle(&h, &pass).await;
    h.settle_running(|_| StageOutcome::Failed {
        error: "Reviewer infrastructure: provider outage".into(),
        infra: false,
    })
    .await;
    h.dispatch().await;
    let state = h.state(&item.id).await;
    assert_eq!(gh.count("pr create"), 0, "{state:?}");
}
