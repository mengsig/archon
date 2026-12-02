//! An `onto` item whose pull request left the open state while it ran: merged,
//! its change is merged over the base and delivered in a pull request of its
//! own that keeps the old one's risk label; closed unmerged, retargeted or
//! merged at another head, it stops with a blocker. The merged pull request's branch is never pushed to. A bare
//! `origin` and the stateful fake `gh`.

use crate::common;

use std::path::Path;

use archon_core::model::ModelPlan;
use archon_core::protocol::{EnqueueRequest, Reply, RepoRef, Request};
use archon_core::pull_request::OntoTarget;
use archon_core::queue::{QueueItem, QueueState};
use common::delivery::{FakeGh, add_origin, origin_of, pushed, record};
use common::{Harness, REPO_NAME, git};
use serde_json::{Value, json};

const PR: &str = "https://github.com/o/r/pull/100";

/// `origin` gains `feature`, one commit past `main`, pushed from a clone
/// that stands for GitHub; returns that clone and the feature's head.
fn feature_on_origin(h: &Harness) -> (std::path::PathBuf, String) {
    let origin = origin_of(h);
    let clone = h.dir.path().join("upstream");
    let (from, to) = (origin.to_str().unwrap(), clone.to_str().unwrap());
    git(h.dir.path(), &["clone", "--quiet", from, to]);
    std::fs::write(clone.join("feature.txt"), "feature\n").unwrap();
    git(&clone, &["add", "feature.txt"]);
    git(&clone, &["commit", "--quiet", "-m", "Feature"]);
    git(&clone, &["push", "--quiet", "origin", "HEAD:feature"]);
    let head = git(&clone, &["rev-parse", "HEAD"]);
    (clone, head)
}

/// GitHub squash-merges `feature` into `main`; returns the squash commit.
fn squash_merge(clone: &Path) -> String {
    git(clone, &["checkout", "--quiet", "--detach", "origin/main"]);
    git(clone, &["merge", "--quiet", "--squash", "origin/feature"]);
    git(clone, &["commit", "--quiet", "-m", "Feature (#100)"]);
    git(clone, &["push", "--quiet", "origin", "HEAD:main"]);
    git(clone, &["rev-parse", "HEAD"])
}

/// Pull request #100 of `feature` into `main` at `head`, as GitHub shows it.
fn shown(head: &str) -> Value {
    json!({
        "id": "PR_node100",
        "number": 100,
        "url": PR,
        "state": "OPEN",
        "headRefName": "feature",
        "headRefOid": head,
        "baseRefName": "main",
        "isCrossRepository": false,
        "headRepository": {"name": "r"},
        "headRepositoryOwner": {"login": "o"},
    })
}

/// A `direct` item onto #100, enqueued and dispatched.
async fn running_onto(h: &Harness) -> QueueItem {
    let asked = EnqueueRequest {
        intent: None,
        onto: Some(OntoTarget::Pr(100)),
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some("direct".into()),
        title: "a follow-up onto 100".into(),
        brief: "a follow-up to #100".into(),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: ModelPlan::default().into(),
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: Default::default(),
        origin: None,
    };
    let Reply::Item(item) = h.cli(Request::Enqueue(asked)).await.unwrap() else {
        panic!("enqueue replied no item");
    };
    h.dispatch().await;
    item
}

/// The item's running stage commits `other.txt` with a `low` risk call and
/// completes; the dispatcher then delivers it. Returns the committed head.
async fn ship_low(h: &Harness, item: &QueueItem) -> String {
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    assert_eq!(stage.run, run.id, "the item's stage runs");
    std::fs::write(run.workspace.join("other.txt"), "other\n").unwrap();
    git(&run.workspace, &["add", "other.txt"]);
    git(&run.workspace, &["commit", "--quiet", "-m", "Follow up"]);
    let checked = git(&run.workspace, &["rev-parse", "HEAD"]);
    let mut structured = record(&run.workspace);
    structured["risk"] = json!({"level": "low", "why": "One new file."});
    structured["pr"]["summary"] = json!("made the follow-up. before: none, now: one file.");
    let outcome = archon_core::run::StageOutcome::Completed {
        summary: "Changed it; cargo test passes".into(),
        structured: Some(structured),
    };
    let agent = stage.aether_agent.clone().expect("an agent");
    archon_daemon::executor::stage_settled(&h.ctx, &agent, outcome)
        .await
        .expect("stage settles");
    h.dispatch().await;
    checked
}

/// The `commit` on the item's ship record, which a merge request takes for
/// the one its review read.
async fn recorded_commit(h: &Harness, item: &QueueItem) -> Value {
    let stages = h.stages(&item.id).await;
    let mut records = stages.iter().filter_map(|stage| stage.structured.as_ref());
    let record = records.find(|record| record.get("pr_url").is_some());
    record.expect("a record naming its pull request")["commit"].clone()
}

async fn setup() -> (Harness, FakeGh, std::path::PathBuf, String) {
    let h = Harness::new().await;
    add_origin(&h);
    let gh = FakeGh::install(&h);
    let (clone, head) = feature_on_origin(&h);
    gh.headed(100, &shown(&head));
    (h, gh, clone, head)
}

#[tokio::test]
async fn a_change_onto_a_pull_request_merged_mid_run_ships_in_a_new_one_over_the_base() {
    let (h, gh, clone, head) = setup().await;
    gh.add_labels(&["risk: low", "risk: medium", "risk: high"]);
    gh.label_pr(100, &["risk: medium"], "The owner's text.");
    let item = running_onto(&h).await;
    let squash = squash_merge(&clone);
    gh.finish_queued(Some("someone"));

    let checked = ship_low(&h, &item).await;

    let QueueState::Succeeded { summary, .. } = h.state(&item.id).await else {
        panic!("the item ships: {:?}", h.state(&item.id).await);
    };
    let origin = origin_of(&h);
    assert_eq!(
        pushed(&origin, "feature"),
        Some(head),
        "#100 is never pushed to"
    );
    let run = h.run(&item.id).await;
    let delivered = pushed(&origin, &run.branch).expect("the run branch is pushed");
    let parents = git(&origin, &["rev-list", "--parents", "-n", "1", &delivered]);
    assert_eq!(
        parents,
        format!("{delivered} {checked} {squash}"),
        "merged over the base"
    );
    assert!(
        summary.contains("RISK: medium"),
        "never lower than #100: {summary}"
    );
    let create = gh.calls().into_iter().find(|c| c.starts_with("pr create"));
    let create = create.expect("a pull request of its own");
    assert!(
        create.contains(&format!("--base main --head {}", run.branch)),
        "{create}"
    );
    let (labels, body) = gh.pr_labels(1);
    assert_eq!(labels, ["risk: medium"], "{body}");
    assert!(
        body.starts_with("<!-- archon-summary -->\nRisk level: medium\n"),
        "{body}"
    );
    assert!(
        body.contains("made the follow-up. before: none, now: one file."),
        "{body}"
    );
    assert!(
        body.contains(&format!("Rerouted: this change was queued to go into {PR}")),
        "{body}"
    );
    assert!(
        body.contains("<!-- archon-risk -->\n## Risk: medium"),
        "{body}"
    );
    assert_eq!(
        git(&h.repo, &["rev-parse", &run.branch]),
        delivered,
        "the run branch is what was delivered"
    );
    let stored = h.item(&item.id).await;
    assert_eq!(
        stored.onto, None,
        "an ordinary item with a pull request of its own now"
    );
}

/// GitHub merges `feature` into `main` with a merge commit; when
/// `conflicting`, `main` then changes `other.txt` too.
fn merge_committed(clone: &Path, conflicting: bool) -> String {
    git(clone, &["checkout", "--quiet", "--detach", "origin/main"]);
    let merge = [
        "merge",
        "--quiet",
        "--no-ff",
        "-m",
        "Merge #100",
        "origin/feature",
    ];
    git(clone, &merge);
    if conflicting {
        std::fs::write(clone.join("other.txt"), "theirs\n").unwrap();
        git(clone, &["add", "other.txt"]);
        git(clone, &["commit", "--quiet", "-m", "Their other"]);
    }
    git(clone, &["push", "--quiet", "origin", "HEAD:main"]);
    git(clone, &["rev-parse", "HEAD"])
}

#[tokio::test]
async fn a_change_onto_a_pull_request_merge_committed_mid_run_ships_over_that_merge() {
    let (h, gh, clone, _head) = setup().await;
    let item = running_onto(&h).await;
    let merged = merge_committed(&clone, false);
    gh.finish_queued(Some("someone"));

    let checked = ship_low(&h, &item).await;

    assert!(matches!(
        h.state(&item.id).await,
        QueueState::Succeeded { .. }
    ));
    let run = h.run(&item.id).await;
    let delivered = pushed(&origin_of(&h), &run.branch).expect("pushed");
    let parents = git(
        &origin_of(&h),
        &["rev-list", "--parents", "-n", "1", &delivered],
    );
    assert_eq!(parents, format!("{delivered} {checked} {merged}"));
    assert_eq!(
        git(&h.repo, &["rev-parse", &run.branch]),
        delivered,
        "the run branch is what was delivered"
    );
    let (_, body) = gh.pr_labels(1);
    assert!(body.contains("which merged into `main`"), "{body}");
}

#[tokio::test]
async fn a_pull_request_retargeted_before_it_merged_stops_the_reroute() {
    let (h, gh, clone, head) = setup().await;
    let item = running_onto(&h).await;
    merge_committed(&clone, false);
    let mut retargeted = shown(&head);
    retargeted["baseRefName"] = json!("release");
    gh.headed(100, &retargeted);
    gh.finish_queued(Some("someone"));

    let checked = ship_low(&h, &item).await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the item stops: {:?}", h.state(&item.id).await);
    };
    assert!(
        error.contains("merged into `release`, but it targeted `main`"),
        "{error}"
    );
    let run = h.run(&item.id).await;
    assert_eq!(pushed(&origin_of(&h), &run.branch), None, "nothing pushed");
    assert_eq!(git(&h.repo, &["rev-parse", &run.branch]), checked);
}

#[tokio::test]
async fn a_rerouted_change_conflicting_with_the_base_s_later_commits_stops() {
    let (h, gh, clone, _head) = setup().await;
    let item = running_onto(&h).await;
    merge_committed(&clone, true);
    gh.finish_queued(Some("someone"));

    ship_low(&h, &item).await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the item stops: {:?}", h.state(&item.id).await);
    };
    assert!(
        error.contains("BLOCKED:") && error.contains("conflicts in:\nother.txt"),
        "{error}"
    );
    let run = h.run(&item.id).await;
    assert_eq!(pushed(&origin_of(&h), &run.branch), None, "nothing pushed");
    assert_eq!(gh.count("pr create"), 0, "no pull request opened");
}

#[tokio::test]
async fn a_pull_request_merged_at_another_head_than_the_frozen_one_stops_the_reroute() {
    let (h, gh, clone, head) = setup().await;
    let item = running_onto(&h).await;
    std::fs::write(clone.join("feature.txt"), "reworked\n").unwrap();
    git(&clone, &["commit", "--quiet", "-am", "Reworked after all"]);
    git(&clone, &["push", "--quiet", "origin", "HEAD:feature"]);
    let moved = git(&clone, &["rev-parse", "HEAD"]);
    squash_merge(&clone);
    let mut shown_moved = shown(&head);
    shown_moved["headRefOid"] = json!(moved);
    gh.headed(100, &shown_moved);
    gh.finish_queued(Some("someone"));

    ship_low(&h, &item).await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the item stops: {:?}", h.state(&item.id).await);
    };
    assert!(
        error.contains(&format!("at head {moved}, not at {head}")),
        "{error}"
    );
    let run = h.run(&item.id).await;
    assert_eq!(pushed(&origin_of(&h), &run.branch), None, "nothing pushed");
    assert!(
        h.item(&item.id).await.onto.is_some(),
        "still queued onto it"
    );
}

#[tokio::test]
async fn a_change_onto_a_pull_request_closed_unmerged_mid_run_stops_with_a_blocker() {
    let (h, gh, _clone, head) = setup().await;
    let item = running_onto(&h).await;
    gh.finish_queued(None);

    let checked = ship_low(&h, &item).await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the item stops: {:?}", h.state(&item.id).await);
    };
    assert!(error.contains("BLOCKED:"), "{error}");
    assert!(
        error.contains(&format!("{PR} was closed without being merged")),
        "{error}"
    );
    let origin = origin_of(&h);
    let run = h.run(&item.id).await;
    assert_eq!(
        pushed(&origin, "feature"),
        Some(head),
        "#100 is never pushed to"
    );
    assert_eq!(pushed(&origin, &run.branch), None, "nothing pushed");
    assert_eq!(
        git(&h.repo, &["rev-parse", &run.branch]),
        checked,
        "the commits stay"
    );
    assert_eq!(gh.count("pr create"), 0, "no pull request opened");
}

/// The new pull request is opened by name in the repository #100 merged in,
/// and the record keeps the commit its review read, not the merge pushed.
#[tokio::test]
async fn a_rerouted_delivery_opens_by_name_and_keeps_the_reviewed_commit_on_record() {
    let (h, gh, clone, _head) = setup().await;
    let item = running_onto(&h).await;
    squash_merge(&clone);
    gh.finish_queued(Some("someone"));

    let checked = ship_low(&h, &item).await;

    assert!(
        matches!(h.state(&item.id).await, QueueState::Succeeded { .. }),
        "{:?}",
        h.state(&item.id).await
    );
    let create = gh.calls().into_iter().find(|c| c.starts_with("pr create"));
    let create = create.expect("a pull request of its own");
    assert!(
        create.ends_with("--body-file - --repo github.com/o/r"),
        "{create}"
    );
    // Its labels too: no repository `gh` selects by then gets them instead.
    let labelling: Vec<String> = gh
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("label "))
        .collect();
    assert!(labelling.iter().any(|c| c.starts_with("label create")));
    for call in &labelling {
        assert!(call.ends_with(" --repo github.com/o/r"), "{call}");
    }
    let run = h.run(&item.id).await;
    let delivered = pushed(&origin_of(&h), &run.branch).expect("pushed");
    assert_ne!(delivered, checked, "a merge of the checked commit");
    assert_eq!(recorded_commit(&h, &item).await, json!(checked));
}

/// `gh` set to work on another repository than the one #100 merged in, or
/// on one of its name on another host, is found out before anything is
/// pushed and before `gh` opens or changes anything there.
#[tokio::test]
async fn a_reroute_stops_before_any_push_when_gh_works_on_another_repository() {
    for elsewhere in ["github.com/fork/r", "ghe.example.com/o/r"] {
        let (h, gh, clone, _head) = setup().await;
        let item = running_onto(&h).await;
        squash_merge(&clone);
        gh.finish_queued(Some("someone"));
        gh.select(elsewhere);

        let checked = ship_low(&h, &item).await;

        let QueueState::Failed { error, .. } = h.state(&item.id).await else {
            panic!("the item stops: {:?}", h.state(&item.id).await);
        };
        let blocked = format!(
            "BLOCKED: `gh` in this repository works on https://{elsewhere}, not on \
             https://github.com/o/r,"
        );
        assert!(error.contains(&blocked), "{error}");
        let run = h.run(&item.id).await;
        assert_eq!(pushed(&origin_of(&h), &run.branch), None, "nothing pushed");
        for changing in ["pr create", "pr edit", "label create"] {
            let calls = gh.calls();
            assert_eq!(gh.count(changing), 0, "no `gh {changing}`: {calls:?}");
        }
        assert_eq!(git(&h.repo, &["rev-parse", &run.branch]), checked);
        let still = h.item(&item.id).await.onto;
        assert!(still.is_some(), "still queued onto it");
    }
}

/// A pull request `gh` lists for the run branch in another repository is
/// refused before it is retargeted, labelled or recorded.
#[tokio::test]
async fn a_pull_request_found_in_another_repository_is_refused_before_it_is_changed() {
    let (h, gh, clone, _head) = setup().await;
    let item = running_onto(&h).await;
    squash_merge(&clone);
    gh.finish_queued(Some("someone"));
    let run = h.run(&item.id).await;
    // Open onto another base, so taking it would retarget it.
    gh.open(&run.branch, "release");
    gh.list_in("fork/r");

    ship_low(&h, &item).await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the item stops: {:?}", h.state(&item.id).await);
    };
    assert!(
        error.contains("BLOCKED: `gh` gave https://github.com/fork/r/pull/7 for this change")
            && error.contains("which is not in github.com/o/r,"),
        "{error}"
    );
    for changing in ["pr create", "pr edit", "label create"] {
        assert_eq!(
            gh.count(changing),
            0,
            "no `gh {changing}`: {:?}",
            gh.calls()
        );
    }
    assert!(
        h.item(&item.id).await.onto.is_some(),
        "still queued onto it"
    );
}

/// A delivery pushes the branch's head, which may be a later commit of the
/// recorded tree than the one a review read: the record keeps naming the
/// reviewed one, which a merge request trusts.
#[tokio::test]
async fn a_delivery_never_replaces_the_commit_its_record_names() {
    let h = Harness::new().await;
    add_origin(&h);
    let gh = FakeGh::install(&h);
    let item = h
        .enqueue_in("direct", "a change", ModelPlan::default())
        .await
        .expect("enqueue");
    h.dispatch().await;
    let run = h.run(&item.id).await;
    let stage = h.running().await.remove(0);
    let structured = common::delivery::change(&run.workspace);
    let reviewed = structured["commit"].clone();
    let empty = ["commit", "--quiet", "--allow-empty", "-m", "Say more"];
    git(&run.workspace, &empty);
    let head = git(&run.workspace, &["rev-parse", "HEAD"]);
    assert_ne!(json!(head), reviewed, "a later commit of the same tree");
    let outcome = archon_core::run::StageOutcome::Completed {
        summary: "Changed it; cargo test passes".into(),
        structured: Some(structured),
    };
    let agent = stage.aether_agent.clone().expect("an agent");
    archon_daemon::executor::stage_settled(&h.ctx, &agent, outcome)
        .await
        .expect("stage settles");
    h.dispatch().await;

    assert!(
        matches!(h.state(&item.id).await, QueueState::Succeeded { .. }),
        "{:?}",
        h.state(&item.id).await
    );
    assert_eq!(pushed(&origin_of(&h), &run.branch), Some(head));
    assert_eq!(gh.count("pr create"), 1);
    assert_eq!(recorded_commit(&h, &item).await, reviewed);
}
