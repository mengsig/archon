//! A plain reviewer refused at read time withholds its pass and nothing more:
//! it neither ships a newer head unreviewed nor hides a later reviewer's blocker.

use crate::common::Harness;
use crate::common::delivery::{FakeGh, blocker, change, closure};
use crate::executor::adaptive_item;
use crate::review_rounds::{fail, finish, handle, read_tally, reporter};
use archon_core::run::StageOutcome;
use serde_json::json;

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
