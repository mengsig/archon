//! Work queued `onto` an existing pull request: enqueue resolves the target
//! with `gh` and freezes it, refuses one Archon could not push to, the
//! item's branch starts from the frozen head, and delivery fast-forwards the
//! pull request's branch. A bare `origin` and a fake `gh`.

use crate::common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use archon_core::error::ArchonError;
use archon_core::model::{Effort, ModelPlan};
use archon_core::protocol::{EnqueueRequest, ItemPatch, Reply, RepoRef, Request};
use archon_core::pull_request::{OntoPullRequest, OntoTarget, PullRequestRef};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::risk::RiskLevel;
use archon_pipeline::layout::{
    EVIDENCE_END, EVIDENCE_START, RISK_END, RISK_START, SUMMARY_END, SUMMARY_START,
};
use common::delivery::{
    add_origin, change, origin_of, pass_by, pushed, record, shipped_by, verdict_on,
};
use common::{Harness, MODEL, PIPELINE, REPO_NAME, REVIEW_MODEL, choice, git, plan};
use serde_json::{Value, json};

/// `pr view <number|url>` shows `pr-<number>.json`, its head the commit
/// `origin` holds for `feature` once `origin` names that repository;
/// `pr list --head <branch>` lists `branch-<branch>.json`, else none;
/// `repo view <owner/name>` grants the permission in
/// `permission-<owner>_<name>`, else WRITE. Edits persist in the PR's JSON;
/// `fail-next-body-edit` refuses the next body edit before applying it,
/// `fail-next-label-edit` the next label edit, saying what it holds, and
/// `edit-after-read` is appended to the body once, just after a metadata read.
const GH: &str = r#"#!/bin/sh
state="$(dirname "$0")/gh-onto"
printf '%s\n' "$*" >> "$state/calls"
case "$1 $2" in
"pr view")
    [ "$4" = "--json" ] || exit 2
    shown="$state/pr-${3##*/}.json"
    [ -f "$shown" ] || { echo "GraphQL: Could not resolve to a PullRequest" >&2; exit 1; }
    if [ "$5" = "labels,body" ] && [ -f "$state/fail-metadata-read" ]; then
        printf 'x' >> "$state/metadata-reads"
        if [ "$(wc -c < "$state/metadata-reads")" -eq "$(cat "$state/fail-metadata-read")" ]; then
            echo "HTTP 502: Bad Gateway" >&2
            exit 1
        fi
    fi
    if [ "$5" = "labels,body" ] && [ -f "$state/metadata-response" ]; then
        cat "$state/metadata-response"
        exit
    fi
    if [ -f "$state/origin" ]; then
        live=$(git --git-dir="$(cat "$state/origin")" rev-parse --verify -q refs/heads/feature) || exit
        sed "s/\"headRefOid\":\"[0-9a-f]*\"/\"headRefOid\":\"$live\"/" "$shown"
    else
        cat "$shown"
    fi
    if [ "$5" = "labels,body" ] && [ -f "$state/edit-after-read" ]; then
        python3 -c '
import json, sys
pr = json.load(open(sys.argv[1]))
pr["body"] += open(sys.argv[2]).read()
json.dump(pr, open(sys.argv[1], "w"))
' "$shown" "$state/edit-after-read"
        rm "$state/edit-after-read"
    fi
    ;;
"pr list")
    if [ "$3 $4 $5 $6 $7" = "--state open --limit 1000 --json" ]; then printf '[]'; exit 0; fi
    [ "$3 $5 $6 $7 $8 $9" = "--head --state open --limit 20 --json" ] || exit 2
    listed="$state/branch-$(printf '%s' "$4" | tr '/' '_').json"
    if [ -f "$listed" ]; then cat "$listed"; else printf '[]'; fi
    ;;
"repo view")
    [ "$4 $5" = "--json viewerPermission" ] || exit 2
    granted="$state/permission-$(printf '%s' "$3" | tr '/' '_')"
    if [ -f "$granted" ]; then permission="$(cat "$granted")"; else permission=WRITE; fi
    printf '{"viewerPermission":"%s"}' "$permission"
    ;;
"label list") printf '[{"name":"risk: low"},{"name":"risk: medium"},{"name":"risk: high"}]' ;;
"pr edit" | "pr merge")
    shown="$state/pr-${3##*/}.json"
    command="$2"
    shift 3
    exec python3 -c '
import json, os, sys, time
from pathlib import Path

shown = Path(sys.argv[1])
state = shown.parent
command, *args = sys.argv[2:]
body_edit = args[:2] == ["--body-file", "-"]
pause = state / "pause-next-body-edit"
if body_edit and pause.exists():
    pause.rename(state / "body-edit-paused")
    deadline = time.monotonic() + 30
    while not (state / "resume-body-edit").exists():
        if time.monotonic() >= deadline:
            sys.exit("timed out waiting to resume the body edit")
        time.sleep(0.01)

refused = state / "fail-next-body-edit"
if body_edit and refused.exists():
    refused.unlink()
    sys.exit("HTTP 502: Bad Gateway")
label_edit = command == "edit" and "--add-label" in args
refused = state / "fail-next-label-edit"
if label_edit and refused.exists():
    said = refused.read_text()
    refused.unlink()
    sys.exit(said)

pr = json.loads(shown.read_bytes())
if command == "merge" and args == ["--disable-auto"]:
    pr["autoMergeRequest"] = None
elif command == "edit" and args and len(args) % 2 == 0:
    for flag, value in zip(args[::2], args[1::2]):
        if flag == "--body-file" and value == "-":
            pr["body"] = sys.stdin.buffer.read().decode("utf-8")
        elif flag == "--add-label":
            if not any(label["name"] == value for label in pr["labels"]):
                pr["labels"].append({"name": value})
        elif flag == "--remove-label":
            pr["labels"] = [label for label in pr["labels"] if label["name"] != value]
        else:
            sys.exit(f"unsupported pr edit option: {flag} {value}")
else:
    sys.exit(f"unsupported pr {command} arguments: {args}")

updated = shown.with_suffix(f".{os.getpid()}.tmp")
updated.write_text(json.dumps(pr, separators=(",", ":")), encoding="utf-8")
updated.replace(shown)
lost = state / "lose-body-edit-reply"
if body_edit and lost.exists():
    lost.unlink()
    sys.exit("HTTP 502 after applying the edit")
' "$shown" "$command" "$@"
    ;;
*) exit 2 ;;
esac
"#;

struct Gh {
    state: PathBuf,
}

impl Gh {
    fn install(h: &Harness) -> Self {
        let binary = &h.ctx.config.github.binary;
        let state = binary.parent().expect("beside the binary").join("gh-onto");
        std::fs::create_dir_all(&state).expect("gh state");
        std::fs::write(binary, GH).expect("gh script");
        std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755)).expect("mode");
        Self { state }
    }

    /// GitHub shows pull request `number` as `pr`'s fields over an open one
    /// of `feature` into `main` at `head`.
    fn show(&self, number: u64, head: &str, pr: Value) -> Value {
        let mut shown = json!({
            "id": format!("PR_node{number}"),
            "number": number,
            "url": format!("https://github.com/o/r/pull/{number}"),
            "state": "OPEN",
            "headRefName": "feature",
            "headRefOid": head,
            "baseRefName": "main",
            "isCrossRepository": false,
            "headRepository": {"name": "r"},
            "headRepositoryOwner": {"login": "o"},
            "labels": [],
            "body": "",
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "statusCheckRollup": [],
            "mergedBy": null,
            "autoMergeRequest": null,
            "createdAt": null,
            "mergedAt": null,
        });
        let fields = shown.as_object_mut().expect("an object");
        fields.extend(pr.as_object().expect("an object").clone());
        let file = self.state.join(format!("pr-{number}.json"));
        std::fs::write(file, shown.to_string()).expect("pull request");
        shown
    }

    /// GitHub shows the head `origin` holds for `feature` from now on.
    fn follow_origin(&self, origin: &Path) {
        std::fs::write(self.state.join("origin"), origin.to_str().unwrap()).expect("origin");
    }

    fn pull_request(&self, number: u64) -> Value {
        let file = self.state.join(format!("pr-{number}.json"));
        let pr: Value = serde_json::from_slice(&std::fs::read(file).expect("pull request"))
            .expect("valid pull request JSON");
        assert_eq!(pr["number"], number);
        assert!(pr["body"].is_string(), "pull request body");
        pr
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.state.join("calls")).unwrap_or_default()
    }

    /// GitHub lists `prs` as the open pull requests of `branch`.
    fn list(&self, branch: &str, prs: &[Value]) {
        let file = format!("branch-{}.json", branch.replace('/', "_"));
        std::fs::write(self.state.join(file), json!(prs).to_string()).expect("listing");
    }
}

/// `origin` gains the branch `feature`, one commit past `main`, pushed from
/// a clone of its own so the harness repository lacks it; returns its head.
fn feature_on_origin(h: &Harness) -> String {
    let origin = origin_of(h);
    let clone = h.dir.path().join("upstream");
    git(
        h.dir.path(),
        &[
            "clone",
            "--quiet",
            origin.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    std::fs::write(clone.join("feature.txt"), "feature\n").unwrap();
    git(&clone, &["add", "feature.txt"]);
    git(&clone, &["commit", "--quiet", "-m", "Feature"]);
    git(&clone, &["push", "--quiet", "origin", "HEAD:feature"]);
    git(&clone, &["rev-parse", "HEAD"])
}

/// Someone else pushes one more commit onto `feature` on `origin`; returns it.
fn move_feature(h: &Harness) -> String {
    let clone = h.dir.path().join("upstream");
    std::fs::write(clone.join("feature.txt"), "moved on\n").unwrap();
    git(
        &clone,
        &["commit", "--quiet", "-am", "Someone else's change"],
    );
    git(&clone, &["push", "--quiet", "origin", "HEAD:feature"]);
    git(&clone, &["rev-parse", "HEAD"])
}

async fn setup() -> (Harness, Gh, String) {
    let h = Harness::new().await;
    add_origin(&h);
    let gh = Gh::install(&h);
    let head = feature_on_origin(&h);
    (h, gh, head)
}

fn request(title: &str, onto: Option<OntoTarget>, depends_on: &[&QueueItem]) -> EnqueueRequest {
    EnqueueRequest {
        intent: None,
        onto,
        stage_timeouts: Default::default(),
        deadline: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some(PIPELINE.into()),
        title: title.into(),
        brief: format!("brief for {title}"),
        priority: Default::default(),
        depends_on: depends_on.iter().map(|item| item.id.clone()).collect(),
        tags: Vec::new(),
        model_plan: plan().into(),
        model_reasons: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: Default::default(),
        origin: None,
    }
}

async fn enqueue_onto(
    h: &Harness,
    title: &str,
    onto: OntoTarget,
) -> Result<QueueItem, ArchonError> {
    match h
        .cli(Request::Enqueue(request(title, Some(onto), &[])))
        .await?
    {
        Reply::Item(item) => Ok(item),
        other => panic!("enqueue replied {other:?}"),
    }
}

fn frozen(target: OntoTarget, number: u64, head: &str) -> Box<OntoPullRequest> {
    let url = format!("https://github.com/o/r/pull/{number}");
    Box::new(OntoPullRequest {
        target,
        pr: PullRequestRef::from_url(&url).unwrap(),
        node_id: Some(format!("PR_node{number}")),
        head_repository: "o/r".into(),
        head_ref: "feature".into(),
        base_ref: "main".into(),
        head_sha: head.into(),
        review_only: false,
    })
}

async fn item_count(h: &Harness) -> usize {
    let query = Default::default();
    h.ctx.store.lock().await.items(&query).unwrap().len()
}

fn head_of(workspace: &Path) -> String {
    git(workspace, &["rev-parse", "HEAD"])
}

#[tokio::test]
async fn onto_a_number_freezes_its_identity_head_and_base_and_get_item_shows_it() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));

    let item = enqueue_onto(&h, "onto 100", OntoTarget::Pr(100))
        .await
        .unwrap();

    let expected = frozen(OntoTarget::Pr(100), 100, &head);
    assert_eq!(item.onto.as_ref(), Some(&expected));
    assert_eq!(
        h.item(&item.id).await.onto,
        Some(expected.clone()),
        "stored"
    );
    let detail = match h
        .cli(Request::GetItem {
            item: item.id.clone(),
        })
        .await
        .unwrap()
    {
        Reply::ItemDetail(detail) => detail,
        other => panic!("get_item replied {other:?}"),
    };
    assert_eq!(detail.item.onto, Some(expected));
}

#[tokio::test]
async fn a_closed_merged_fork_or_unpushable_target_is_refused_at_enqueue_with_the_reason() {
    let (h, gh, head) = setup().await;
    gh.show(101, &head, json!({"state": "CLOSED"}));
    gh.show(102, &head, json!({"state": "MERGED"}));
    gh.show(
        103,
        &head,
        json!({"isCrossRepository": true, "headRepositoryOwner": {"login": "fork"}}),
    );
    gh.show(104, &head, json!({"headRepository": null}));
    gh.show(106, &head, json!({"headRepository": {"name": "ro"}}));
    std::fs::write(gh.state.join("permission-o_ro"), "READ").unwrap();

    for (number, reason) in [
        (101, "it is closed"),
        (102, "it is merged"),
        (103, "its head `fork/r` is a fork"),
        (104, "its head repository is gone"),
        (105, "Could not resolve to a PullRequest"),
        (106, "no write access to `o/ro`"),
    ] {
        let refused = enqueue_onto(&h, "refused", OntoTarget::Pr(number)).await;
        let error = refused.expect_err("refused").to_string();
        assert!(error.contains(reason), "#{number}: {error}");
    }
    let zero = enqueue_onto(&h, "refused", OntoTarget::Pr(0)).await;
    assert!(zero.is_err(), "#0 names no pull request");
    assert_eq!(item_count(&h).await, 0, "nothing was queued");
}

#[tokio::test]
async fn a_replay_returns_the_frozen_item_after_its_pull_request_merged() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));
    let mut keyed = request("onto 100", Some(OntoTarget::Pr(100)), &[]);
    keyed.idempotency_key = Some("onto-key".into());
    let Reply::Item(first) = h.cli(Request::Enqueue(keyed.clone())).await.unwrap() else {
        panic!("enqueue replied no item");
    };
    gh.show(100, "f".repeat(40).as_str(), json!({"state": "MERGED"}));

    let Reply::Item(replayed) = h.cli(Request::Enqueue(keyed.clone())).await.unwrap() else {
        panic!("replay replied no item");
    };
    assert_eq!(replayed.id, first.id, "the same item");
    assert_eq!(replayed.onto, Some(frozen(OntoTarget::Pr(100), 100, &head)));
    keyed.onto = Some(OntoTarget::Pr(101));
    let other = h.cli(Request::Enqueue(keyed)).await;
    assert!(other.is_err(), "another target is no replay");
    assert_eq!(item_count(&h).await, 1);
}

#[tokio::test]
async fn onto_is_refused_for_a_pipeline_without_a_worktree() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));
    let mut ask = request("ask onto 100", Some(OntoTarget::Pr(100)), &[]);
    ask.pipeline = Some("ask".into());
    let mut stages = std::collections::BTreeMap::new();
    let answer = common::choice(common::MODEL, archon_core::model::Effort::Medium);
    stages.insert("answer".to_owned(), vec![answer]);
    ask.model_plan = archon_core::model::ModelPlan(stages).into();

    let error = h.cli(Request::Enqueue(ask)).await.expect_err("refused");
    assert!(
        error.to_string().contains("does not work in a worktree"),
        "{error}"
    );
    assert_eq!(item_count(&h).await, 0, "nothing was queued");
}

#[tokio::test]
async fn onto_with_dependencies_is_refused_before_github_is_asked() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));
    let first = h.enqueue("first").await;

    let asked = request("second", Some(OntoTarget::Pr(100)), &[&first]);
    let refused = h.cli(Request::Enqueue(asked)).await.expect_err("refused");

    assert!(
        refused
            .to_string()
            .contains("cannot also stack on dependencies"),
        "{refused}"
    );
    let calls = std::fs::read_to_string(gh.state.join("calls")).unwrap_or_default();
    assert!(!calls.contains("pr view"), "{calls}");
    assert_eq!(item_count(&h).await, 1);

    let onto = enqueue_onto(&h, "onto", OntoTarget::Pr(100)).await.unwrap();
    let patch = ItemPatch {
        add_depends_on: vec![first.id.clone()],
        ..ItemPatch::default()
    };
    let update = Request::UpdateItem {
        item: onto.id.clone(),
        patch,
    };
    let refused = h.cli(update).await.expect_err("refused");
    assert!(
        refused.to_string().contains("cannot also stack"),
        "{refused}"
    );
    assert!(h.item(&onto.id).await.dependencies.is_empty());
}

#[tokio::test]
async fn onto_an_item_resolves_to_the_pull_request_it_delivered_to() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));
    let undelivered = h.enqueue("not yet delivered").await;
    let refused = enqueue_onto(&h, "too early", OntoTarget::Item(undelivered.id.clone())).await;
    let error = refused.expect_err("no pull request yet").to_string();
    assert!(
        error.contains("has delivered no pull request yet"),
        "{error}"
    );

    h.dispatch().await;
    let run = h.run(&undelivered.id).await;
    let pr = PullRequestRef::from_url("https://github.com/o/r/pull/100").unwrap();
    let mut store = h.ctx.store.lock().await;
    store.record_run_pull_request(&run.id, &pr, None).unwrap();
    drop(store);

    let target = OntoTarget::Item(undelivered.id.clone());
    let item = enqueue_onto(&h, "onto the item", target.clone())
        .await
        .unwrap();
    assert_eq!(item.onto, Some(frozen(target, 100, &head)));

    let again = OntoTarget::Item(item.id.clone());
    let stacked = enqueue_onto(&h, "onto the onto item", again.clone())
        .await
        .unwrap();
    assert_eq!(
        stacked.onto,
        Some(frozen(again, 100, &head)),
        "its frozen target"
    );
}

#[tokio::test]
async fn onto_a_branch_needs_exactly_one_open_pull_request_of_it() {
    let (h, gh, head) = setup().await;
    let shown = gh.show(100, &head, json!({}));
    let other = gh.show(9, &head, json!({}));

    let none = enqueue_onto(&h, "none", OntoTarget::Branch("feature".into())).await;
    assert!(
        none.expect_err("no pull request")
            .to_string()
            .contains("GitHub lists 0")
    );
    gh.list("feature", &[shown.clone(), other]);
    let two = enqueue_onto(&h, "two", OntoTarget::Branch("feature".into())).await;
    assert!(
        two.expect_err("two pull requests")
            .to_string()
            .contains("GitHub lists 2")
    );
    let odd = enqueue_onto(&h, "odd", OntoTarget::Branch("--force".into())).await;
    assert!(
        odd.expect_err("no branch")
            .to_string()
            .contains("no plain branch name")
    );

    gh.list("feature", &[shown]);
    let target = OntoTarget::Branch("feature".into());
    let item = enqueue_onto(&h, "one", target.clone()).await.unwrap();
    assert_eq!(item.onto, Some(frozen(target, 100, &head)));
}

#[tokio::test]
async fn an_onto_items_worktree_starts_from_the_frozen_head_and_its_agents_are_told() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));
    let item = enqueue_onto(&h, "onto 100", OntoTarget::Pr(100))
        .await
        .unwrap();
    // The pull request moves on after enqueue; the item keeps what was frozen.
    gh.show(100, &"f".repeat(40), json!({}));
    let known = std::process::Command::new("git")
        .arg("-C")
        .arg(&h.repo)
        .args(["cat-file", "-e", &format!("{head}^{{commit}}")])
        .status()
        .unwrap();
    assert!(!known.success(), "the harness repository lacks the head");

    h.dispatch().await;

    let run = h.run(&item.id).await;
    assert_eq!(head_of(&run.workspace), head, "forked from the frozen head");
    assert_ne!(run.branch, "feature", "a branch of its own");
    let implement = h.backend.requests().remove(0);
    let told = &implement.instructions;
    assert!(told.contains("\n## Existing pull request\n"), "{told}");
    assert!(told.contains("https://github.com/o/r/pull/100"), "{told}");
    assert!(told.contains(&head), "{told}");
}

/// `origin`'s `main` gains a commit the harness repository never fetched, and
/// `feature` is one commit on top of it; returns that base and the head.
fn feature_past_a_moved_base(h: &Harness) -> (String, String) {
    let clone = h.dir.path().join("upstream");
    git(&clone, &["checkout", "--quiet", "--detach", "origin/main"]);
    std::fs::write(clone.join("landed.txt"), "landed\n").unwrap();
    git(&clone, &["add", "landed.txt"]);
    git(&clone, &["commit", "--quiet", "-m", "Landed upstream"]);
    git(&clone, &["push", "--quiet", "origin", "HEAD:main"]);
    let base = git(&clone, &["rev-parse", "HEAD"]);
    std::fs::write(clone.join("readme.txt"), "one line\n").unwrap();
    git(&clone, &["add", "readme.txt"]);
    git(&clone, &["commit", "--quiet", "-m", "One line"]);
    git(
        &clone,
        &["push", "--quiet", "--force", "origin", "HEAD:feature"],
    );
    (base, git(&clone, &["rev-parse", "HEAD"]))
}

/// Queue `pipeline` onto #100, shown at `head`, and dispatch it.
async fn dispatch_onto(h: &Harness, gh: &Gh, pipeline: &str, head: &str) -> QueueItem {
    gh.show(100, head, json!({}));
    let mut asked = request("onto 100", Some(OntoTarget::Pr(100)), &[]);
    asked.pipeline = Some(pipeline.into());
    asked.model_plan = ModelPlan::default().into();
    let Reply::Item(item) = h.cli(Request::Enqueue(asked)).await.unwrap() else {
        panic!("enqueue replied no item");
    };
    h.dispatch().await;
    item
}

#[tokio::test]
async fn an_onto_change_starts_at_the_fetched_base_when_the_local_base_refs_are_behind() {
    for pipeline in ["review", "direct"] {
        let (h, gh, _) = setup().await;
        let stale = git(&h.repo, &["rev-parse", "main"]);
        let (base, head) = feature_past_a_moved_base(&h);
        assert_eq!(git(&h.repo, &["rev-parse", "origin/main"]), stale);

        dispatch_onto(&h, &gh, pipeline, &head).await;

        let prompt = h.backend.requests().remove(0).objective;
        assert!(
            prompt.contains(&format!("`{base}`")),
            "{pipeline}: {prompt}"
        );
        assert!(!prompt.contains(&stale), "{pipeline}: {prompt}");
        assert_eq!(git(&h.repo, &["rev-parse", "origin/main"]), base);
        assert_eq!(git(&h.repo, &["rev-parse", "main"]), stale, "left alone");
    }
}

#[tokio::test]
async fn an_onto_review_ignores_a_local_base_that_already_holds_the_head() {
    let (h, gh, _) = setup().await;
    let (base, head) = feature_past_a_moved_base(&h);
    // The operator merged the pull request locally and has not pushed it.
    git(&h.repo, &["fetch", "--quiet", "origin", "feature"]);
    git(&h.repo, &["merge", "--quiet", "--ff-only", &head]);

    dispatch_onto(&h, &gh, "review", &head).await;

    let prompt = h.backend.requests().remove(0).objective;
    let starts = prompt.split("where the change starts (`").nth(1);
    let starts = starts.and_then(|rest| rest.split('`').next());
    assert_eq!(starts, Some(base.as_str()), "{prompt}");
}

#[tokio::test]
async fn an_onto_item_whose_base_cannot_be_fetched_fails_instead_of_using_a_stale_ref() {
    let (h, gh, head) = setup().await;
    git(&origin_of(&h), &["update-ref", "-d", "refs/heads/main"]);

    let item = dispatch_onto(&h, &gh, "review", &head).await;

    let state = h.item(&item.id).await.state;
    let QueueState::Failed { error, .. } = &state else {
        panic!("expected a failed item, got {state:?}");
    };
    assert!(error.contains("the base `main`"), "{error}");
    assert!(error.contains("`origin` has no branch `main`"), "{error}");
    assert!(h.backend.requests().is_empty(), "no stage ran");

    git(&h.repo, &["push", "--quiet", "origin", "main"]);
    retry(&h, &item).await;
    h.dispatch().await;
    assert_eq!(h.backend.requests().len(), 1, "it starts once fetchable");
}

/// An item onto #100 through `direct`, dispatched, whose one stage commits a
/// change; returns the item and that change's commit once delivery ran.
async fn delivered_onto(h: &Harness, before_settle: impl FnOnce()) -> (QueueItem, String) {
    let mut asked = request("onto 100", Some(OntoTarget::Pr(100)), &[]);
    asked.pipeline = Some("direct".into());
    asked.model_plan = archon_core::model::ModelPlan::default().into();
    let Reply::Item(item) = h.cli(Request::Enqueue(asked)).await.unwrap() else {
        panic!("enqueue replied no item");
    };
    h.dispatch().await;
    before_settle();
    let stage = h.running().await.remove(0);
    let outcome = shipped_by(h, &stage, "Changed it; cargo test passes", json!({})).await;
    let commit = head_of(&h.run(&item.id).await.workspace);
    h.settle_running(|_| outcome.clone()).await;
    h.dispatch().await;
    (item, commit)
}

#[tokio::test]
async fn an_onto_item_fast_forwards_the_pull_request_and_only_adds_its_risk_section() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));
    let origin = origin_of(&h);
    gh.follow_origin(&origin);

    let (item, commit) = delivered_onto(&h, || {}).await;

    let QueueState::Succeeded { summary, .. } = h.state(&item.id).await else {
        panic!("the item ships: {:?}", h.state(&item.id).await);
    };
    let url = "https://github.com/o/r/pull/100";
    let line = format!("SHIPPED: updated #100 to {commit} ({url})");
    assert!(summary.ends_with(&line), "{summary}");
    assert_eq!(pushed(&origin, "feature"), Some(commit.clone()));
    let ancestry = [
        "merge-base",
        "--is-ancestor",
        head.as_str(),
        commit.as_str(),
    ];
    git(&origin, &ancestry);
    let run = h.run(&item.id).await;
    assert_eq!(pushed(&origin, &run.branch), None, "no branch of its own");
    let calls = gh.calls();
    for untouched in ["pr create", "pr merge", "pr ready", "--title", "--base"] {
        assert!(!calls.contains(untouched), "{untouched}: {calls}");
    }
    let pr = gh.pull_request(100);
    let body = pr["body"].as_str().unwrap();
    assert!(
        body.starts_with("<!-- archon-summary -->\nRisk level: high\n"),
        "{body}"
    );
    assert!(
        body.contains("<!-- archon-risk -->\n## Risk: high"),
        "{body}"
    );
    let stages = h.stages(&item.id).await;
    assert_eq!(archon_core::run::pr_url(stages.iter()), Some(url));
}

#[tokio::test]
async fn an_onto_delivery_never_lowers_the_pull_request_s_risk_label() {
    for label in ["risk: high", "Risk:High"] {
        assert_human_risk_label_stays(label).await;
    }
}

async fn assert_human_risk_label_stays(label: &str) {
    let (h, gh, head) = setup().await;
    let before =
        "<!-- archon-risk -->\n## Risk: medium\nold\n<!-- /archon-risk -->\n\nThe owner's text.";
    let labels = json!([{"name": "bug"}, {"name": label}]);
    let shown = json!({"labels": labels, "body": before,
        "autoMergeRequest": {"mergeMethod": "SQUASH"}});
    gh.show(100, &head, shown);
    gh.follow_origin(&origin_of(&h));
    let item = enqueue_direct_onto(&h, "a small fix onto 100").await;
    h.dispatch().await;
    settle_item(&h, &item, |workspace| {
        let mut record = change_elsewhere(workspace);
        record["risk"] = json!({"level": "low", "why": "One line in a test."});
        record["pr"]["summary"] =
            json!("fixed the flaky test. before: 1 in 20 runs failed; now: none.");
        record["evidence"] = json!([{"kind": "table", "caption": "200 runs",
            "columns": ["", "before", "after"], "rows": [["failures", "11", "0"]]}]);
        record
    })
    .await;

    let QueueState::Succeeded { summary, .. } = h.state(&item.id).await else {
        panic!("the item ships: {:?}", h.state(&item.id).await);
    };
    assert!(
        summary.contains(&format!("RISK: high, labelled `{label}`")),
        "{summary}"
    );
    let calls = gh.calls();
    assert!(
        !calls.contains("--add-label") && !calls.contains("--remove-label"),
        "{calls}"
    );
    let pr = gh.pull_request(100);
    assert!(
        !pr["autoMergeRequest"].is_null(),
        "a person's auto-merge stays"
    );
    assert_eq!(pr["labels"], labels);
    assert_low_report_kept_at_high(pr["body"].as_str().unwrap());
    assert_eq!(h.item(&item.id).await.risk, Some(RiskLevel::High));
}

/// The owner's body after a low follow-up raised to high: both reports, their text.
fn assert_low_report_kept_at_high(body: &str) {
    let summary = "<!-- archon-summary -->\nRisk level: high\n\n## What changed\n\n\
                   fixed the flaky test. before: 1 in 20 runs failed; now: none.";
    assert!(body.starts_with(summary), "{body}");
    assert!(
        body.contains("The pull request's risk was already `high`"),
        "{body}"
    );
    assert!(body.contains("One line in a test."), "{body}");
    assert!(body.contains("| failures | 11 | 0 |"), "{body}");
    assert!(
        body.contains("<!-- archon-risk -->\n## Risk: high\n"),
        "{body}"
    );
    assert_eq!(
        body.split_once(RISK_END).unwrap().1,
        "\n\nThe owner's text."
    );
    assert!(body.contains("\nold\n"), "{body}");
    for marker in [SUMMARY_START, EVIDENCE_START, RISK_START] {
        assert_eq!(body.matches(marker).count(), 1, "{marker} once: {body}");
    }
}

const HIGH_SUMMARY: &str = "Changed delivery and authorization.";
const LOW_SUMMARY: &str = "Corrected a typo in the instructions.";
const HIGH_EVIDENCE: &str = "Authorization cases";
const LOW_EVIDENCE: &str = "Documentation checks";

fn with_report(mut record: Value, level: RiskLevel, summary: &str, evidence: &str) -> Value {
    assert!(record["commit"].is_string(), "a committed change");
    assert!(record["pr"].is_object(), "a pull request report");
    record["risk"] = json!({"level": level, "why": summary});
    record["pr"]["summary"] = json!(summary);
    record["evidence"] = json!([{"kind": "table", "caption": evidence,
        "columns": ["Check", "Result"], "rows": [[evidence, "passed"]]}]);
    record
}

const HUMAN_TEXT: [&str; 4] = [
    " \tOwner’s introduction.\r\n\r\n",
    "\r\n\r\n  Keep two trailing spaces here.  \r\n\r\n",
    "\n\nOwner's notes between sections.\n\n",
    "\r\n\r\nLast line without a final newline. \t",
];

/// When GitHub enabled the auto-merge request Archon asked for.
const ARCHON_ENABLED_AT: &str = "2026-11-01T10:00:00Z";

#[tokio::test]
async fn an_onto_high_then_low_delivery_keeps_both_reports_and_blocks_auto_merge() {
    let (h, gh, head) = setup().await;
    let [intro, middle, notes, end] = HUMAN_TEXT;
    let body = format!(
        "{intro}{SUMMARY_START}\nRisk level: medium\n\n## What changed\n\nOriginal change.\n{SUMMARY_END}\
         {middle}{EVIDENCE_START}\n## Evidence\n\nOriginal evidence.\n{EVIDENCE_END}\
         {notes}{RISK_START}\n## Risk: medium\n\nOriginal reason.\n{RISK_END}{end}"
    );
    gh.show(
        100,
        &head,
        json!({"body": body, "labels": [
        {"name": "bug"}, {"name": "risk: low"}, {"name": "Risk:Medium"}],
        "autoMergeRequest": {"mergeMethod": "SQUASH", "enabledAt": ARCHON_ENABLED_AT}}),
    );
    let origin = origin_of(&h);
    gh.follow_origin(&origin);
    let armed = "ship_armed:https://github.com/o/r/pull/100";
    let record = json!({"level": "medium", "enabled_at": ARCHON_ENABLED_AT, "asked_at": null});
    h.ctx
        .store
        .lock()
        .await
        .kv_set(armed, &record.to_string())
        .unwrap();

    let high = enqueue_direct_onto(&h, "change authorization").await;
    h.dispatch().await;
    settle_item(&h, &high, |tree| {
        with_report(change(tree), RiskLevel::High, HIGH_SUMMARY, HIGH_EVIDENCE)
    })
    .await;
    assert_shipped_high(&h, &high).await;
    assert_high_metadata(&gh);
    let QueueState::Succeeded { summary, .. } = h.state(&high.id).await else {
        panic!("the item ships");
    };
    assert!(summary.contains("auto-merge was turned off"), "{summary}");
    assert_eq!(h.kv(armed).await, None);
    let first_head = pushed(&origin, "feature").expect("the PR head");
    assert_ne!(first_head, head);

    let low = enqueue_direct_onto(&h, "correct instructions").await;
    assert_eq!(low.onto.as_ref().unwrap().head_sha, first_head);
    h.dispatch().await;
    settle_item(&h, &low, |tree| {
        with_report(
            change_elsewhere(tree),
            RiskLevel::Low,
            LOW_SUMMARY,
            LOW_EVIDENCE,
        )
    })
    .await;
    assert_shipped_high(&h, &low).await;
    assert_high_metadata(&gh);
    let last_head = pushed(&origin, "feature").expect("the PR head");
    assert_ne!(last_head, first_head);
    git(
        &origin,
        &["merge-base", "--is-ancestor", &first_head, &last_head],
    );

    assert_accumulated_reports(&gh.pull_request(100));
}

fn assert_accumulated_reports(pr: &Value) {
    let body = pr["body"].as_str().unwrap();
    let [summary, evidence, risk] = sections(body, HUMAN_TEXT);
    assert!(summary.starts_with("\nRisk level: high\n"), "{body}");
    assert!(risk.starts_with("\n## Risk: high\n"), "{body}");
    assert!(
        risk.contains("The pull request's risk was already `high`"),
        "{body}"
    );
    assert_in_order(summary, ["Original change.", HIGH_SUMMARY, LOW_SUMMARY]);
    assert_in_order(
        evidence,
        [
            "Original evidence.",
            "| Authorization cases | passed |",
            "| Documentation checks | passed |",
        ],
    );
    assert_in_order(risk, ["Original reason.", HIGH_SUMMARY, LOW_SUMMARY]);
}

fn sections<'a>(body: &'a str, human: [&str; 4]) -> [&'a str; 3] {
    let markers = [
        (SUMMARY_START, SUMMARY_END),
        (EVIDENCE_START, EVIDENCE_END),
        (RISK_START, RISK_END),
    ];
    let mut remaining = body;
    let sections = std::array::from_fn(|index| {
        let (open, close) = markers[index];
        let (outside, inside) = remaining.split_once(open).expect(open);
        assert_eq!(outside, human[index], "human text before {open}");
        let (detail, rest) = inside.split_once(close).expect(close);
        assert!(!rest.contains(open), "{open} occurs once");
        remaining = rest;
        detail
    });
    assert_eq!(remaining, human[3], "human text after all sections");
    sections
}

fn assert_in_order(mut section: &str, entries: [&str; 3]) {
    for entry in entries {
        let (_, after) = section
            .split_once(entry)
            .unwrap_or_else(|| panic!("{entry:?} in {section:?}"));
        assert!(
            !after.contains(entry),
            "{entry:?} occurs once in {section:?}"
        );
        section = after;
    }
}

async fn assert_shipped_high(h: &Harness, item: &QueueItem) {
    let QueueState::Succeeded { summary, .. } = h.state(&item.id).await else {
        panic!("the item ships: {:?}", h.state(&item.id).await);
    };
    assert!(summary.contains("RISK: high"), "{summary}");
    assert_eq!(h.item(&item.id).await.risk, Some(RiskLevel::High));
}

fn assert_high_metadata(gh: &Gh) {
    let pr = gh.pull_request(100);
    assert_eq!(
        pr["labels"],
        json!([{"name": "bug"}, {"name": "risk: high"}])
    );
    assert!(pr["autoMergeRequest"].is_null(), "{pr}");
    let calls = gh.calls();
    let merges = calls.lines().filter(|line| line.starts_with("pr merge "));
    assert!(
        merges.eq(["pr merge https://github.com/o/r/pull/100 --disable-auto"]),
        "{calls}"
    );
}

#[tokio::test]
async fn an_onto_delivery_with_unreadable_metadata_fails_before_pushing() {
    let (h, gh, head) = setup().await;
    let before = gh.show(100, &head, json!({"body": "The owner's text."}));
    let origin = origin_of(&h);
    gh.follow_origin(&origin);
    std::fs::write(gh.state.join("metadata-response"), r#"{"labels":[]}"#).unwrap();

    let (item, commit) = delivered_onto(&h, || {}).await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the delivery fails: {:?}", h.state(&item.id).await);
    };
    assert!(
        error.contains("https://github.com/o/r/pull/100") && error.contains("could not be read"),
        "{error}"
    );
    assert!(error.contains("missing field `body`"), "{error}");
    assert!(
        h.kv(&format!("ship_retry:{}", h.run(&item.id).await.id))
            .await
            .is_none()
    );
    assert_ne!(commit, head, "the item had a change to push");
    assert_eq!(pushed(&origin, "feature"), Some(head));
    assert_eq!(gh.pull_request(100), before);
    let calls = gh.calls();
    assert!(calls.contains("--json labels,body"), "{calls}");
    assert!(
        !calls.contains("pr edit") && !calls.contains("pr merge"),
        "{calls}"
    );
}

#[tokio::test]
async fn an_onto_delivery_retry_after_an_applied_body_edit_keeps_one_report() {
    let (mut h, gh, head) = setup().await;
    gh.show(100, &head, json!({"body": "The owner's text."}));
    let origin = origin_of(&h);
    gh.follow_origin(&origin);
    std::fs::write(gh.state.join("lose-body-edit-reply"), "").unwrap();
    let item = enqueue_direct_onto(&h, "change authorization").await;
    h.dispatch().await;
    settle_item(&h, &item, |tree| {
        with_report(change(tree), RiskLevel::High, HIGH_SUMMARY, HIGH_EVIDENCE)
    })
    .await;

    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    let run = h.run(&item.id).await;
    let retry = format!("ship_retry:{}", run.id);
    assert!(
        h.kv(&retry).await.is_some(),
        "a missing edit reply causes a retry"
    );
    let delivered_head = pushed(&origin, "feature").unwrap();
    assert_ne!(delivered_head, head);
    let applied = gh.pull_request(100);
    let body = applied["body"].as_str().unwrap();
    let identity = format!("<!-- archon-delivery {delivered_head} -->");
    assert_eq!(body.matches(&identity).count(), 1, "{body}");
    assert_eq!(
        body.matches("| Authorization cases | passed |").count(),
        1,
        "{body}"
    );

    retry_due(&mut h, &item).await;

    assert_shipped_high(&h, &item).await;
    assert!(h.kv(&retry).await.is_none());
    assert_eq!(pushed(&origin, "feature"), Some(delivered_head));
    assert_eq!(
        gh.pull_request(100),
        applied,
        "the applied report is replayed once"
    );
}

/// GitHub failing to show the metadata just after the push is retried, and
/// the lower label was replaced before the push, so nothing sits under it.
#[tokio::test]
async fn a_transient_read_after_the_push_is_retried_under_the_raised_label() {
    let (mut h, gh, head) = setup().await;
    gh.show(
        100,
        &head,
        json!({"labels": [{"name": "risk: low"}], "body": LOW_BODY}),
    );
    let origin = origin_of(&h);
    gh.follow_origin(&origin);
    std::fs::write(gh.state.join("fail-metadata-read"), "2").unwrap();
    let item = enqueue_direct_onto(&h, "change authorization").await;
    h.dispatch().await;
    settle_item(&h, &item, |tree| {
        with_report(change(tree), RiskLevel::High, HIGH_SUMMARY, HIGH_EVIDENCE)
    })
    .await;

    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    assert_ne!(pushed(&origin, "feature"), Some(head), "the push happened");
    let raised = h.kv("ship_raised:https://github.com/o/r/pull/100").await;
    assert_eq!(raised.as_deref(), Some("high"));
    let pr = gh.pull_request(100);
    assert_eq!(pr["labels"], json!([{"name": "risk: high"}]), "{pr}");

    retry_due(&mut h, &item).await;

    assert_shipped_high(&h, &item).await;
    assert_raised_from_low(&gh.pull_request(100));
}

/// A lower label GitHub will not replace for the moment holds the push back
/// until a retry replaces it: no commit is pushed under it.
#[tokio::test]
async fn a_transient_refusal_to_replace_a_lower_label_holds_the_push() {
    let (mut h, gh, head) = setup().await;
    let origin = refuse_label_edit(&gh, &h, &head, "HTTP 502: Bad Gateway");
    let item = deliver_high_onto(&h).await;

    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    let run = h.run(&item.id).await;
    assert!(h.kv(&format!("ship_retry:{}", run.id)).await.is_some());
    assert_eq!(pushed(&origin, "feature"), Some(head), "nothing pushed");
    let pr = gh.pull_request(100);
    assert_eq!(pr["labels"], json!([{"name": "risk: low"}]), "{pr}");
    assert_eq!(pr["body"], LOW_BODY, "{pr}");

    retry_due(&mut h, &item).await;

    assert_shipped_high(&h, &item).await;
    assert_raised_from_low(&gh.pull_request(100));
}

/// A lower label only a person can replace fails the delivery, visibly and
/// before anything is pushed.
#[tokio::test]
async fn a_refusal_to_replace_a_lower_label_fails_before_the_push() {
    let (h, gh, head) = setup().await;
    let origin = refuse_label_edit(&gh, &h, &head, "HTTP 403: permission denied");
    let item = deliver_high_onto(&h).await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the delivery fails: {:?}", h.state(&item.id).await);
    };
    assert!(
        error.contains("BLOCKED") && error.contains("permission denied"),
        "{error}"
    );
    assert_eq!(pushed(&origin, "feature"), Some(head), "nothing pushed");
    let pr = gh.pull_request(100);
    assert_eq!(pr["labels"], json!([{"name": "risk: low"}]), "{pr}");
    assert_eq!(pr["body"], LOW_BODY, "{pr}");
}

/// Pull request 100 reads low, and GitHub refuses its next label edit with `said`.
fn refuse_label_edit(gh: &Gh, h: &Harness, head: &str, said: &str) -> PathBuf {
    gh.show(
        100,
        head,
        json!({"labels": [{"name": "risk: low"}], "body": LOW_BODY}),
    );
    let origin = origin_of(h);
    gh.follow_origin(&origin);
    std::fs::write(gh.state.join("fail-next-label-edit"), said).unwrap();
    origin
}

/// An item that delivers a high-risk change onto pull request 100.
async fn deliver_high_onto(h: &Harness) -> QueueItem {
    let item = enqueue_direct_onto(h, "change authorization").await;
    h.dispatch().await;
    settle_item(h, &item, |tree| {
        with_report(change(tree), RiskLevel::High, HIGH_SUMMARY, HIGH_EVIDENCE)
    })
    .await;
    item
}

/// A person's edit of the description made after the delivery first read it,
/// while it pushes, is kept: the body is read again just before it is written.
#[tokio::test]
async fn a_description_edit_made_during_the_push_is_kept() {
    let (h, gh, head) = setup().await;
    gh.show(
        100,
        &head,
        json!({"labels": [{"name": "risk: low"}], "body": LOW_BODY}),
    );
    gh.follow_origin(&origin_of(&h));
    let edit = "\n\nThe owner's note, written during the push.";
    std::fs::write(gh.state.join("edit-after-read"), edit).unwrap();
    let item = enqueue_direct_onto(&h, "change authorization").await;
    h.dispatch().await;
    settle_item(&h, &item, |tree| {
        with_report(change(tree), RiskLevel::High, HIGH_SUMMARY, HIGH_EVIDENCE)
    })
    .await;

    assert_shipped_high(&h, &item).await;
    let pr = gh.pull_request(100);
    assert_raised_from_low(&pr);
    let body = pr["body"].as_str().unwrap();
    assert_eq!(body.matches(edit.trim()).count(), 1, "{body}");
}

/// A body edit GitHub refuses for the moment after the push is retried: the
/// raised label is already set and the raised level kept meanwhile.
#[tokio::test]
async fn a_transient_body_edit_after_the_push_is_retried_and_the_raised_risk_holds() {
    let (mut h, gh, head) = setup().await;
    gh.show(
        100,
        &head,
        json!({"labels": [{"name": "risk: low"}], "body": LOW_BODY}),
    );
    let origin = origin_of(&h);
    gh.follow_origin(&origin);
    std::fs::write(gh.state.join("fail-next-body-edit"), "").unwrap();
    let item = enqueue_direct_onto(&h, "change authorization").await;
    h.dispatch().await;
    settle_item(&h, &item, |tree| {
        with_report(change(tree), RiskLevel::High, HIGH_SUMMARY, HIGH_EVIDENCE)
    })
    .await;

    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");
    assert_ne!(pushed(&origin, "feature"), Some(head), "the push happened");
    let raised = h.kv("ship_raised:https://github.com/o/r/pull/100").await;
    assert_eq!(raised.as_deref(), Some("high"));
    let pr = gh.pull_request(100);
    assert_eq!(pr["labels"], json!([{"name": "risk: high"}]), "{pr}");
    assert_eq!(pr["body"], LOW_BODY, "the refused edit wrote nothing");

    retry_due(&mut h, &item).await;

    assert_shipped_high(&h, &item).await;
    assert_raised_from_low(&gh.pull_request(100));
}

const LOW_BODY: &str = "<!-- archon-risk -->\n## Risk: low\n\nEarlier.\n<!-- /archon-risk -->";

/// The pull request that read low reads high, keeping what it said before.
fn assert_raised_from_low(pr: &Value) {
    assert_eq!(pr["labels"], json!([{"name": "risk: high"}]), "{pr}");
    let body = pr["body"].as_str().unwrap();
    assert!(
        body.contains("Earlier.") && body.contains(HIGH_SUMMARY),
        "{body}"
    );
    assert!(!body.contains(RiskLevel::Low.meaning()), "{body}");
}

#[tokio::test]
async fn overlapping_onto_deliveries_wait_to_fast_forward_and_keep_both_reports() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));
    gh.follow_origin(&origin_of(&h));
    std::fs::write(gh.state.join("pause-next-body-edit"), "").unwrap();
    let first = enqueue_direct_onto(&h, "change authorization").await;
    h.dispatch().await;

    let (second, second_head) = tokio::time::timeout(Duration::from_secs(25), async {
        let first_delivery = settle_item(&h, &first, |tree| {
            with_report(change(tree), RiskLevel::High, HIGH_SUMMARY, HIGH_EVIDENCE)
        });
        let (_, second) = tokio::join!(
            first_delivery,
            deliver_while_body_edit_is_paused(&h, &gh, &head)
        );
        second
    })
    .await
    .expect("both deliveries finish after the first edit is released");

    assert_shipped_high(&h, &first).await;
    assert_shipped_high(&h, &second).await;
    assert_eq!(pushed(&origin_of(&h), "feature"), Some(second_head));
    let pr = gh.pull_request(100);
    let body = pr["body"].as_str().unwrap();
    let (_, summary) = body.split_once(SUMMARY_START).unwrap();
    let (summary, _) = summary.split_once(SUMMARY_END).unwrap();
    assert!(
        summary.find(HIGH_SUMMARY).unwrap() < summary.find(LOW_SUMMARY).unwrap(),
        "{body}"
    );
    for row in [
        "| Authorization cases | passed |",
        "| Documentation checks | passed |",
    ] {
        assert_eq!(body.matches(row).count(), 1, "{body}");
    }
}

async fn deliver_while_body_edit_is_paused(
    h: &Harness,
    gh: &Gh,
    original_head: &str,
) -> (QueueItem, String) {
    let paused = gh.state.join("body-edit-paused");
    while !paused.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let origin = origin_of(h);
    let first_head = pushed(&origin, "feature").expect("the first delivery pushed before editing");
    assert_ne!(first_head, original_head);
    let second = enqueue_direct_onto(h, "correct instructions").await;
    assert_eq!(second.onto.as_ref().unwrap().head_sha, first_head);
    h.dispatch().await;
    let run = h.run(&second.id).await;
    let report = with_report(
        change_elsewhere(&run.workspace),
        RiskLevel::Low,
        LOW_SUMMARY,
        LOW_EVIDENCE,
    );
    let second_head = report["commit"].as_str().unwrap().to_owned();
    assert_ne!(second_head, first_head);
    let metadata_reads = gh.calls().matches("--json labels,body").count();
    let mut finishing = Box::pin(settle_item(h, &second, |_| report));
    tokio::select! {
        () = &mut finishing => panic!("the second delivery finished while the first edit was paused"),
        () = async {
            while !h.ctx.runs.lock().await.shipping.contains(&run.id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        } => {}
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut finishing)
            .await
            .is_err(),
        "the second delivery waits for the first edit"
    );
    assert_eq!(
        gh.calls().matches("--json labels,body").count(),
        metadata_reads,
        "the second delivery waits to read metadata"
    );
    assert_eq!(
        pushed(&origin, "feature"),
        Some(first_head),
        "the second delivery waits to push"
    );
    std::fs::write(gh.state.join("resume-body-edit"), "").unwrap();
    finishing.await;
    (second, second_head)
}

/// An `adaptive` item onto #100 whose lead is running, and the frozen head.
async fn adaptive_onto(h: &Harness, head: &str) -> (QueueItem, archon_core::run::StageRun) {
    let mut asked = request("reviewed onto 100", Some(OntoTarget::Pr(100)), &[]);
    asked.pipeline = Some("adaptive".into());
    let build = vec![choice(MODEL, Effort::Medium)];
    asked.model_plan = ModelPlan([("build".to_owned(), build)].into()).into();
    let Reply::Item(item) = h.cli(Request::Enqueue(asked)).await.unwrap() else {
        panic!("enqueue replied no item");
    };
    h.dispatch().await;
    let lead = h.running().await.remove(0);
    let workspace = h.run(&item.id).await.workspace;
    assert_eq!(
        head_of(&workspace),
        head,
        "the branch starts at the frozen head"
    );
    (item, lead)
}

/// The review gate reads an onto item's change from the frozen head: a
/// reviewer whose diff starts there read all of it, not part of the pull request's.
#[tokio::test]
async fn a_reviewer_reading_from_the_frozen_head_read_the_whole_onto_change() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));
    gh.follow_origin(&origin_of(&h));
    let (item, lead) = adaptive_onto(&h, &head).await;
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let built = shipped_by(&h, &lead, "Built", pass_by(std::slice::from_ref(&reviewer))).await;
    let mut verdict = verdict_on(&built, "pass");
    verdict["base"] = head.clone().into();
    h.backend.complete_delegated(&reviewer, verdict);
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;

    let state = h.state(&item.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
}

/// A reviewer who read only from a commit after the frozen head still needs an anchor.
#[tokio::test]
async fn a_reviewer_reading_from_after_the_frozen_head_still_needs_an_anchor() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));
    gh.follow_origin(&origin_of(&h));
    let (item, lead) = adaptive_onto(&h, &head).await;
    let reviewer = h
        .backend
        .delegate(lead.aether_agent.as_ref().unwrap(), REVIEW_MODEL);
    let first = shipped_by(&h, &lead, "Built", json!({})).await;
    let first_head = verdict_on(&first, "pass")["head"].clone();
    let built = shipped_by(
        &h,
        &lead,
        "Built, then fixed",
        pass_by(std::slice::from_ref(&reviewer)),
    )
    .await;
    let mut verdict = verdict_on(&built, "pass");
    verdict["base"] = first_head;
    h.backend.complete_delegated(&reviewer, verdict);
    h.settle_running(|_| built.clone()).await;
    h.dispatch().await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the review is refused: {:?}", h.state(&item.id).await);
    };
    assert!(error.contains("read only from"), "{error}");
}

#[tokio::test]
async fn a_head_that_moved_since_enqueue_fails_delivery_without_a_force_push() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));
    gh.follow_origin(&origin_of(&h));
    let mut moved = String::new();

    let (item, commit) = delivered_onto(&h, || moved = move_feature(&h)).await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("the item fails: {:?}", h.state(&item.id).await);
    };
    assert!(error.contains(&head) && error.contains(&moved), "{error}");
    assert!(error.contains("never force-pushes"), "{error}");
    assert_eq!(pushed(&origin_of(&h), "feature"), Some(moved), "kept");
    assert_ne!(commit, head, "the item had a change of its own");
    assert!(!gh.calls().contains("pr edit"));
}

/// A delivered onto item has no branch of its own on `origin`: a child is
/// not stacked on it and it is not refreshed, both told to queue `onto` it.
#[tokio::test]
async fn a_delivered_onto_item_is_neither_stacked_on_nor_refreshed() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));
    gh.follow_origin(&origin_of(&h));
    let (parent, _) = delivered_onto(&h, || {}).await;
    assert!(matches!(
        h.state(&parent.id).await,
        QueueState::Succeeded { .. }
    ));

    let refresh = Request::RefreshItem {
        item: parent.id.clone(),
        model_plan: None,
        model_reasons: None,
        stage_timeouts: Default::default(),
    };
    let refused = h.orchestrator(refresh).await.unwrap_err().to_string();
    let advice = format!("`onto` {}", parent.id);
    assert!(refused.contains(&advice), "{refused}");
    let asked = request("child", None, &[&parent]);
    let Reply::Item(child) = h.cli(Request::Enqueue(asked)).await.unwrap() else {
        panic!("enqueue replied no item");
    };
    h.dispatch().await;

    let QueueState::Failed { error, .. } = h.state(&child.id).await else {
        panic!("the child does not start: {:?}", h.state(&child.id).await);
    };
    assert!(error.contains(&advice), "{error}");
    assert!(error.contains("https://github.com/o/r/pull/100"), "{error}");
}

/// A pull request an `onto` item delivered into belongs to its owner and
/// holds commits Archon never reviewed: no route merges it or turns on its
/// auto-merge, and the refusal names it.
#[tokio::test]
async fn a_delivered_onto_pull_request_is_never_merged_or_auto_merged() {
    let (h, gh, head) = setup().await;
    gh.show(100, &head, json!({}));
    gh.follow_origin(&origin_of(&h));
    let (item, _) = delivered_onto(&h, || {}).await;
    let pr = "https://github.com/o/r/pull/100";
    let before = gh.calls();
    let raise = Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch: archon_core::protocol::RepoPatch {
            autonomy_max: Some(
                archon_core::autonomy::AutonomyPatch::parse_list("merge=auto").unwrap(),
            ),
            ..Default::default()
        },
    };
    h.cli(raise).await.expect("repo update");

    let auto = Request::UpdateItem {
        item: item.id.clone(),
        patch: ItemPatch {
            autonomy: Some(archon_core::autonomy::AutonomyPatch::parse_list("merge=auto").unwrap()),
            ..ItemPatch::default()
        },
    };
    let requests = [
        Request::RequestMerge {
            item: item.id.clone(),
            reason: None,
        },
        auto,
    ];
    for request in requests {
        let refused = h.orchestrator(request).await.unwrap_err().to_string();
        assert!(
            refused.contains(pr) && refused.contains("by hand"),
            "{refused}"
        );
    }
    let merge = Request::MergeItem {
        item: item.id.clone(),
        ignore_checks: true,
        chat: false,
    };
    let refused = h.cli(merge).await.unwrap_err().to_string();
    assert!(
        refused.contains(pr) && refused.contains("by hand"),
        "{refused}"
    );
    assert_eq!(gh.calls(), before, "GitHub was not asked to merge");
    assert!(!gh.calls().contains("pr merge"));
}

/// A `direct` item onto #100, enqueued.
async fn enqueue_direct_onto(h: &Harness, title: &str) -> QueueItem {
    let mut asked = request(title, Some(OntoTarget::Pr(100)), &[]);
    asked.pipeline = Some("direct".into());
    asked.model_plan = archon_core::model::ModelPlan::default().into();
    match h.cli(Request::Enqueue(asked)).await.unwrap() {
        Reply::Item(item) => item,
        Reply::EnqueueAdvised { item, .. } => *item,
        other => panic!("enqueue replied {other:?}"),
    }
}

/// The running stage of `item`'s last run completes with the record of
/// `ship` run in its worktree; the dispatcher then delivers it.
async fn settle_item(h: &Harness, item: &QueueItem, ship: impl FnOnce(&Path) -> Value) {
    let mut runs = h.ctx.store.lock().await.runs_for_item(&item.id).unwrap();
    let run = runs.pop().expect("a run");
    let stage = h
        .running()
        .await
        .into_iter()
        .find(|stage| stage.run == run.id)
        .expect("the item's stage runs");
    let outcome = archon_core::run::StageOutcome::Completed {
        summary: "Changed it; cargo test passes".into(),
        structured: Some(ship(&run.workspace)),
    };
    let agent = stage.aether_agent.clone().expect("an agent");
    archon_daemon::executor::stage_settled(&h.ctx, &agent, outcome)
        .await
        .expect("stage settles");
    h.dispatch().await;
}

/// What a refresh agent does with `sha`: merge it, and where `resolve` names
/// a file and its content, resolve the conflict there.
fn merge_head(tree: &Path, sha: &str, resolve: Option<(&str, &str)>) {
    let merging = std::process::Command::new("git")
        .arg("-C")
        .arg(tree)
        .args([
            "-c",
            "user.name=Archon Test",
            "-c",
            "user.email=test@archon.invalid",
        ])
        .args(["merge", "--quiet", "--no-edit", sha])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    let Some((file, content)) = resolve else {
        assert!(merging.status.success(), "a clean merge");
        return;
    };
    assert!(!merging.status.success(), "the pull request head conflicts");
    std::fs::write(tree.join(file), content).unwrap();
    git(tree, &["add", file]);
    git(tree, &["commit", "--quiet", "--no-edit"]);
}

/// Two items onto #100 start from one head; the first ships, so the second
/// fails at delivery. Returns the second, with the head the first pushed.
async fn second_onto_item_failed(
    h: &Harness,
    gh: &Gh,
    head: &str,
    second_ships: impl FnOnce(&Path) -> Value,
) -> (QueueItem, String) {
    gh.show(100, head, json!({}));
    gh.follow_origin(&origin_of(h));
    let first = enqueue_direct_onto(h, "first").await;
    let second = enqueue_direct_onto(h, "second").await;
    h.dispatch().await;
    settle_item(h, &first, change).await;
    let first_head = pushed(&origin_of(h), "feature").expect("the first shipped");
    assert_ne!(first_head, head, "the pull request head moved");
    settle_item(h, &second, second_ships).await;
    let QueueState::Failed { error, .. } = h.state(&second.id).await else {
        panic!("the second fails: {:?}", h.state(&second.id).await);
    };
    assert!(error.contains("`refresh_item`"), "{error}");
    (second, first_head)
}

/// The first item's file with other content: its change conflicts.
fn change_the_same_file(workspace: &Path) -> Value {
    std::fs::write(workspace.join("change.txt"), "a different change\n").unwrap();
    git(workspace, &["add", "change.txt"]);
    git(
        workspace,
        &["commit", "--quiet", "-m", "Change the thing too"],
    );
    record(workspace)
}

/// Another file than the first item's: its change merges cleanly.
fn change_elsewhere(workspace: &Path) -> Value {
    std::fs::write(workspace.join("other.txt"), "other\n").unwrap();
    git(workspace, &["add", "other.txt"]);
    git(
        workspace,
        &["commit", "--quiet", "-m", "Change another thing"],
    );
    record(workspace)
}

async fn refresh(h: &Harness, item: &QueueItem) -> Result<QueueItem, ArchonError> {
    let request = Request::RefreshItem {
        item: item.id.clone(),
        model_plan: None,
        model_reasons: None,
        stage_timeouts: Default::default(),
    };
    match h.orchestrator(request).await? {
        Reply::Item(item) => Ok(item),
        other => panic!("refresh replied {other:?}"),
    }
}

/// The second of two items onto one pull request failed because the first
/// moved its head: a refresh merges that head, and the second then
/// fast-forwards the pull request from it.
#[tokio::test]
async fn a_refresh_merges_the_moved_pull_request_head_and_ships_as_a_fast_forward() {
    let (h, gh, head) = setup().await;
    let (second, first_head) = second_onto_item_failed(&h, &gh, &head, change_elsewhere).await;
    let run = h.run(&second.id).await;

    let fix = refresh(&h, &second).await.expect("queued");
    assert_eq!(fix.title, format!("Refresh {} onto feature", second.id));
    assert!(
        fix.brief.contains(&format!("git merge {first_head}")),
        "{}",
        fix.brief
    );
    let onto = fix.onto.as_ref().expect("still onto the pull request");
    assert_eq!(onto.head_sha, first_head, "frozen at the merged head");
    assert_eq!(
        refresh(&h, &second).await.unwrap().id,
        fix.id,
        "queued once"
    );

    h.dispatch().await;
    let fixing = h
        .ctx
        .store
        .lock()
        .await
        .runs_for_item(&fix.id)
        .unwrap()
        .remove(0);
    assert_eq!(fixing.branch, run.branch, "the item's own branch");
    merge_head(&fixing.workspace, &first_head, None);
    let merged = git(&fixing.workspace, &["rev-parse", "HEAD"]);
    settle_item(&h, &fix, record).await;

    let state = h.state(&fix.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    assert_eq!(pushed(&origin_of(&h), "feature"), Some(merged.clone()));
    git(
        &origin_of(&h),
        &["merge-base", "--is-ancestor", &first_head, &merged],
    );
    let calls = gh.calls();
    for untouched in ["pr create", "--title", "--base"] {
        assert!(!calls.contains(untouched), "{untouched}: {calls}");
    }
    let again = refresh(&h, &second).await.unwrap_err().to_string();
    assert!(again.contains("nothing to refresh"), "{again}");
}

/// A change that conflicts with the moved head is resolved by the refresh's agent.
#[tokio::test]
async fn a_refresh_of_an_onto_item_resolves_a_conflict_with_the_moved_head() {
    let (h, gh, head) = setup().await;
    let (second, first_head) = second_onto_item_failed(&h, &gh, &head, change_the_same_file).await;

    let fix = refresh(&h, &second).await.expect("queued");
    h.dispatch().await;
    let fixing = h
        .ctx
        .store
        .lock()
        .await
        .runs_for_item(&fix.id)
        .unwrap()
        .remove(0);
    merge_head(
        &fixing.workspace,
        &first_head,
        Some(("change.txt", "both changes\n")),
    );
    let merged = git(&fixing.workspace, &["rev-parse", "HEAD"]);
    settle_item(&h, &fix, record).await;

    let state = h.state(&fix.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    assert_eq!(pushed(&origin_of(&h), "feature"), Some(merged));
}

/// A refresh that did not merge the moved head delivers nothing.
#[tokio::test]
async fn an_onto_refresh_that_did_not_merge_the_moved_head_pushes_nothing() {
    let (h, gh, head) = setup().await;
    let (second, first_head) = second_onto_item_failed(&h, &gh, &head, change_elsewhere).await;

    let fix = refresh(&h, &second).await.expect("queued");
    h.dispatch().await;
    let fixing = h
        .ctx
        .store
        .lock()
        .await
        .runs_for_item(&fix.id)
        .unwrap()
        .remove(0);
    settle_item(&h, &fix, |_| record(&fixing.workspace)).await;

    assert!(matches!(h.state(&fix.id).await, QueueState::Failed { .. }));
    assert_eq!(pushed(&origin_of(&h), "feature"), Some(first_head));
}

async fn retry(h: &Harness, item: &QueueItem) {
    let retry = Request::RetryItem {
        item: item.id.clone(),
        model_plan: None,
        model_reasons: None,
        fresh: false,
        brief_append: None,
        stage_timeouts: Default::default(),
    };
    h.cli(retry).await.expect("retry");
    h.dispatch().await;
}

/// The second item's branch merged the head the first pushed, as its agent
/// would: `(second, that head, the merge)`.
async fn second_holds_the_moved_head(
    h: &Harness,
    gh: &Gh,
    head: &str,
) -> (QueueItem, String, String) {
    let (second, first_head) = second_onto_item_failed(h, gh, head, change_elsewhere).await;
    let run = h.run(&second.id).await;
    merge_head(&run.workspace, &first_head, None);
    let merged = git(&run.workspace, &["rev-parse", "HEAD"]);
    (second, first_head, merged)
}

/// A refresh of an item whose branch holds its pull request's moved head
/// queues nothing: the item is frozen at that head instead, and its next
/// delivery fast-forwards the pull request from it.
#[tokio::test]
async fn a_refresh_of_a_branch_holding_the_moved_head_freezes_it_there_and_it_ships() {
    let (h, gh, head) = setup().await;
    let (second, first_head, merged) = second_holds_the_moved_head(&h, &gh, &head).await;

    let refreshed = refresh(&h, &second).await.expect("refreshed in place");
    assert_eq!(refreshed.id, second.id, "no refresh is queued");
    let frozen = |item: &QueueItem| item.onto.as_ref().expect("onto").head_sha.clone();
    assert_eq!(frozen(&refreshed), first_head);
    let stored = h.ctx.store.lock().await.item(&second.id).unwrap();
    assert_eq!(frozen(&stored), first_head, "recorded");
    let prefix = format!("restack_fix:{}:", second.id);
    assert!(
        h.ctx
            .store
            .lock()
            .await
            .kv_prefix(&prefix)
            .unwrap()
            .is_empty()
    );

    retry(&h, &second).await;
    settle_item(&h, &second, record).await;
    let state = h.state(&second.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    assert_eq!(pushed(&origin_of(&h), "feature"), Some(merged));
}

/// Delivery itself takes a branch that holds the moved head: pushing it is
/// still a fast-forward of the pull request, leased on that head.
#[tokio::test]
async fn a_delivery_holding_the_moved_head_fast_forwards_from_it() {
    let (h, gh, head) = setup().await;
    let (second, first_head, merged) = second_holds_the_moved_head(&h, &gh, &head).await;

    retry(&h, &second).await;
    settle_item(&h, &second, record).await;
    let state = h.state(&second.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    let origin = origin_of(&h);
    assert_eq!(pushed(&origin, "feature"), Some(merged.clone()));
    git(
        &origin,
        &["merge-base", "--is-ancestor", &first_head, &merged],
    );
    let stored = h.ctx.store.lock().await.item(&second.id).unwrap();
    assert_eq!(
        stored.onto.expect("onto").head_sha,
        head,
        "frozen as queued"
    );
}

/// Make the waiting delivery retry of `item`'s run due, as after its wait.
async fn retry_due(h: &mut Harness, item: &QueueItem) {
    let runs = h.ctx.store.lock().await.runs_for_item(&item.id).unwrap();
    let key = format!("ship_retry:{}", runs.last().expect("a run").id);
    let retry: Value = serde_json::from_str(&h.kv(&key).await.expect("a retry")).unwrap();
    let due = json!({"failures": retry["failures"], "next_at": "2000-01-01T00:00:00Z"});
    h.ctx
        .store
        .lock()
        .await
        .kv_set(&key, &due.to_string())
        .unwrap();
    h.restart();
    archon_daemon::executor::recover(&h.ctx).await.unwrap();
    h.dispatch().await;
}

/// GitHub showing the moved head a delivery pushed over is behind the push,
/// on the try that pushed and on one that finds the push already made.
#[tokio::test]
async fn a_delivery_over_the_moved_head_waits_for_github_to_show_it() {
    let (mut h, gh, head) = setup().await;
    let (second, first_head, merged) = second_holds_the_moved_head(&h, &gh, &head).await;
    std::fs::remove_file(gh.state.join("origin")).unwrap();
    gh.show(100, &first_head, json!({}));

    retry(&h, &second).await;
    settle_item(&h, &second, record).await;
    assert_eq!(pushed(&origin_of(&h), "feature"), Some(merged.clone()));
    retry_due(&mut h, &second).await;
    let state = h.state(&second.id).await;
    assert!(matches!(state, QueueState::Running { .. }), "{state:?}");

    gh.follow_origin(&origin_of(&h));
    retry_due(&mut h, &second).await;
    let state = h.state(&second.id).await;
    assert!(matches!(state, QueueState::Succeeded { .. }), "{state:?}");
    assert_eq!(pushed(&origin_of(&h), "feature"), Some(merged));
}
