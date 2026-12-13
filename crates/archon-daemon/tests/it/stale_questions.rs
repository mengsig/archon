//! Open questions close by themselves once no answer could still do anything,
//! and closing never applies what was asked.
use crate::common;
use crate::operator_authority::{
    cited, confirmation, deliver, github, grant, granted, harness, user, watched,
};
use crate::operator_merge::{
    PR_ONE, delivering, green, merge_calls, merge_of, request_merge, shipped,
};

use archon_core::aether_ids::{AetherAgentId, AetherQuestionRef};
use archon_core::autonomy::{AutonomyPatch, ReviewLevel};
use archon_core::config::{AetherMode, Config};
use archon_core::github::WatcherChange;
use archon_core::id::{LessonId, QuestionId, QueueItemId};
use archon_core::lesson::{LessonDraft, LessonKind, LessonPatch};
use archon_core::merge::{MergeAuthority, MergeState};
use archon_core::notify::{FeedEntry, Question};
use archon_core::protocol::{
    Clearable, ItemPatch, PauseTarget, Reply, RepoPatch, RepoRef, Request,
};
use archon_daemon::executor::coordination;
use common::delivery::FakeGh;
use common::{Harness, ORCHESTRATOR, REPO_NAME, git};

pub(crate) async fn reconcile(h: &Harness) {
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        coordination::reconcile(&h.ctx),
    )
    .await
    .expect("reconciliation must not deadlock")
    .expect("a pass");
}

pub(crate) async fn stored(h: &Harness, id: &QuestionId) -> Question {
    h.ctx.store.lock().await.question(id).expect("question")
}

/// The answer `id` closed with, which every surface and history shows.
pub(crate) async fn closed_with(h: &Harness, id: &QuestionId) -> String {
    let question = stored(h, id).await;
    assert!(!question.is_open(), "still open: {}", question.text);
    let open = h.ctx.store.lock().await.questions(true).unwrap();
    assert!(open.iter().all(|q| &q.id != id), "still listed as open");
    question.answer.expect("a reason")
}

async fn system_lines(h: &Harness) -> Vec<String> {
    let feed = h.ctx.store.lock().await.feed_after(0, 500).unwrap();
    feed.into_iter()
        .filter_map(|item| match item.entry {
            FeedEntry::System { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

async fn asked_confirmation(h: &Harness) -> Question {
    deliver(h, 1, user("grant requested merges")).await;
    confirmation(h, 1).await
}

fn answer(question: &QuestionId, text: &str) -> Request {
    Request::Answer {
        chat: false,
        question: question.clone(),
        text: text.into(),
    }
}

fn ship_locally() -> Request {
    Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch: RepoPatch {
            ship: Some(archon_core::repo::ShipMode::Local),
            ..Default::default()
        },
    }
}

#[tokio::test]
async fn a_confirmation_whose_change_is_in_force_closes() {
    let h = harness(AetherMode::Dedicated).await;
    let question = asked_confirmation(&h).await;
    reconcile(&h).await;
    assert!(stored(&h, &question.id).await.is_open(), "still applicable");

    h.cli(grant(true)).await.expect("the operator sets it");
    reconcile(&h).await;

    let reason = closed_with(&h, &question.id).await;
    assert!(reason.contains("already in force"), "{reason}");
}

#[tokio::test]
async fn repository_settings_close_the_confirmation_once_applied_elsewhere() {
    let h = harness(AetherMode::Dedicated).await;
    let settings = Request::SetSettings {
        legacy_proposals: false,
        repo: Some(RepoRef(REPO_NAME.into())),
        settings: archon_core::settings::OperatorSettings {
            budgets_enabled: Some(false),
            ..Default::default()
        },
    };
    let question = asked_at(&h, 1, settings.clone()).await;
    reconcile(&h).await;
    assert!(stored(&h, &question.id).await.is_open());

    h.cli(settings).await.expect("set the repository overlay");
    reconcile(&h).await;

    let reason = closed_with(&h, &question.id).await;
    assert!(reason.contains("already in force"), "{reason}");
}

#[tokio::test]
async fn a_confirmation_that_can_no_longer_apply_closes_and_says_so() {
    let h = harness(AetherMode::Dedicated).await;
    let question = asked_confirmation(&h).await;
    h.cli(ship_locally()).await.expect("another change");

    reconcile(&h).await;

    let reason = closed_with(&h, &question.id).await;
    assert!(reason.contains("can no longer be applied"), "{reason}");
    assert!(!granted(&h).await, "closing applies nothing");
    let lines = system_lines(&h).await;
    let told = format!("Q{} is closed", question.number);
    assert!(lines.iter().any(|l| l.starts_with(&told)), "{lines:?}");
    assert!(h.cli(answer(&question.id, "yes")).await.is_err());
    assert!(!granted(&h).await);
}

#[tokio::test]
async fn rejecting_a_stale_confirmation_by_alias_closes_it() {
    let h = harness(AetherMode::Dedicated).await;
    let question = asked_confirmation(&h).await;
    h.cli(ship_locally()).await.expect("another change");

    deliver(&h, 2, user(&format!("/reject {}", question.number))).await;

    assert_eq!(closed_with(&h, &question.id).await, "no");
    assert!(!granted(&h).await);
}

/// As an interrupted daemon leaves it: no longer waiting, its question open.
async fn left_open_as(h: &Harness, question: &Question, state: &str) {
    let key = format!("authority_confirmation:{}", question.id);
    let mut store = h.ctx.store.lock().await;
    let saved = store.kv_get(&key).unwrap().unwrap();
    assert!(saved.contains(r#""state":"waiting""#), "{saved}");
    let saved = saved.replace(r#""state":"waiting""#, &format!(r#""state":"{state}""#));
    store.kv_set(&key, &saved).unwrap();
}

#[tokio::test]
async fn no_closes_a_confirmation_that_was_applied_but_left_open() {
    let h = harness(AetherMode::Dedicated).await;
    let question = asked_confirmation(&h).await;
    left_open_as(&h, &question, "applied").await;

    h.cli(answer(&question.id, "decline"))
        .await
        .expect("a no closes");

    assert_eq!(closed_with(&h, &question.id).await, "decline");
}

#[tokio::test]
async fn a_bare_no_closes_a_confirmation_that_no_longer_waits() {
    for state in ["executing", "applied", "declined"] {
        let h = harness(AetherMode::Dedicated).await;
        let question = asked_confirmation(&h).await;
        left_open_as(&h, &question, state).await;

        deliver(&h, 2, user("yes")).await;
        assert!(stored(&h, &question.id).await.is_open(), "{state}: a yes");
        deliver(&h, 3, user("no")).await;

        assert_eq!(closed_with(&h, &question.id).await, "no", "{state}");
        assert!(!granted(&h).await);
    }
}

#[tokio::test]
async fn a_bare_no_still_closes_after_a_stale_yes_was_refused() {
    let h = harness(AetherMode::Dedicated).await;
    let question = asked_confirmation(&h).await;
    h.cli(ship_locally()).await.expect("another change");
    deliver(&h, 2, user(&format!("/answer {} yes", question.number))).await;
    assert!(stored(&h, &question.id).await.is_open());

    deliver(&h, 3, user("no")).await;

    assert_eq!(closed_with(&h, &question.id).await, "no");
    assert!(!granted(&h).await);
}

#[tokio::test]
async fn a_later_bare_no_leaves_an_applicable_confirmation_open() {
    let h = harness(AetherMode::Dedicated).await;
    let question = asked_confirmation(&h).await;
    deliver(&h, 2, user("let me think")).await;

    deliver(&h, 3, user("no")).await;

    assert!(stored(&h, &question.id).await.is_open());
    deliver(&h, 4, user(&format!("/answer {} no", question.number))).await;
    assert_eq!(closed_with(&h, &question.id).await, "no");
    assert!(!granted(&h).await);
}

#[tokio::test]
async fn a_github_no_closes_a_confirmation_whose_repository_was_removed() {
    let h = harness(AetherMode::Shared).await;
    let _fake = watched(&h, None).await;
    deliver(&h, 1, github("grant requested merges", 1)).await;
    let question = confirmation(&h, 1).await;
    let remove = Request::RepoRemove {
        repo: RepoRef(REPO_NAME.into()),
    };
    h.cli(remove).await.expect("removed");

    let reject = format!("@archon /answer {} no", question.number);
    deliver(&h, 2, github(&reject, 2)).await;
    assert!(stored(&h, &question.id).await.is_open(), "another thread");
    deliver(&h, 3, github(&reject, 1)).await;

    assert_eq!(closed_with(&h, &question.id).await, "no");
}

/// Ask the operator to confirm `action`, which changes nothing.
pub(crate) async fn asked_no_op(h: &Harness, action: Request) -> Question {
    asked_at(h, 1, action).await
}

/// `asked_no_op`, citing the operator's message delivered as `seq`.
pub(crate) async fn asked_at(h: &Harness, seq: u64, action: Request) -> Question {
    deliver(h, seq, user("grant requested merges")).await;
    let request = cited(action, seq, "grant requested merges");
    match h.orchestrator(request).await {
        Ok(Reply::Question(question)) => question,
        other => panic!("a confirmation: {other:?}"),
    }
}

#[tokio::test]
async fn a_confirmation_to_clear_directives_that_are_not_there_closes() {
    let h = harness(AetherMode::Dedicated).await;
    let question = asked_no_op(&h, Request::ClearDirective { directive: None }).await;

    reconcile(&h).await;

    let reason = closed_with(&h, &question.id).await;
    assert!(reason.contains("already in force"), "{reason}");
}

#[tokio::test]
async fn a_watcher_confirmation_already_in_force_closes() {
    let h = harness(AetherMode::Dedicated).await;
    let _fake = watched(&h, None).await;
    let enable = Request::ConfigureGithubWatcher {
        change: WatcherChange::Enable { repository: None },
    };
    let question = asked_no_op(&h, enable).await;

    reconcile(&h).await;

    let reason = closed_with(&h, &question.id).await;
    assert!(reason.contains("already in force"), "{reason}");
}

#[tokio::test]
async fn a_registration_of_a_registered_path_closes_as_unappliable() {
    let h = harness(AetherMode::Dedicated).await;
    let add = Request::RepoAdd(archon_core::protocol::RepoAdd {
        path: h.repo.clone(),
        name: Some("again".into()),
        ship: None,
        base_branch: None,
        default_pipeline: None,
        auto_merge: false,
        github_watch: false,
    });
    let question = asked_no_op(&h, add).await;

    reconcile(&h).await;

    let reason = closed_with(&h, &question.id).await;
    assert!(reason.contains("already registered"), "{reason}");
}

#[tokio::test]
async fn matching_repo_settings_can_still_refresh_commit_authority() {
    let h = harness(AetherMode::Dedicated).await;
    let update = Request::RepoUpdate {
        repo: RepoRef(REPO_NAME.into()),
        patch: RepoPatch {
            base_branch: Clearable::Set("main".into()),
            ..Default::default()
        },
    };
    let question = asked_no_op(&h, update).await;
    git(
        &h.repo,
        &["config", "user.email", "new-author@example.invalid"],
    );

    reconcile(&h).await;

    assert!(stored(&h, &question.id).await.is_open());
    assert!(
        !system_lines(&h)
            .await
            .iter()
            .any(|line| line.contains("new-author"))
    );
    h.cli(answer(&question.id, "yes"))
        .await
        .expect("refresh the identity");
    assert_eq!(closed_with(&h, &question.id).await, "yes");
    assert!(
        system_lines(&h)
            .await
            .iter()
            .any(|line| line.contains("new-author"))
    );
}

#[tokio::test]
async fn a_hard_pause_marker_keeps_the_resume_confirmation_open() {
    let h = harness(AetherMode::Dedicated).await;
    let marker = "global_pause_hard";
    h.ctx.store.lock().await.kv_set(marker, "1").unwrap();
    let resume = Request::Resume(PauseTarget::Global { hard: false });
    let question = asked_no_op(&h, resume).await;

    reconcile(&h).await;

    assert!(stored(&h, &question.id).await.is_open());
    assert!(h.ctx.store.lock().await.kv_get(marker).unwrap().is_some());
    h.cli(answer(&question.id, "yes"))
        .await
        .expect("release hard pause");
    assert_eq!(closed_with(&h, &question.id).await, "yes");
    assert!(h.ctx.store.lock().await.kv_get(marker).unwrap().is_none());
}

#[tokio::test]
async fn checking_a_queued_autonomy_change_preserves_the_learned_plan() {
    let h = harness(AetherMode::Dedicated).await;
    let repo = RepoRef(REPO_NAME.into());
    h.cli(Request::RepoUpdate {
        repo,
        patch: RepoPatch {
            autonomy_max: Some(AutonomyPatch::parse_list("review=standard").unwrap()),
            ..Default::default()
        },
    })
    .await
    .unwrap();
    let item = h
        .enqueue_in("adaptive", "test review", Default::default())
        .await
        .unwrap();
    assert_eq!(item.autonomy.review, ReviewLevel::Standard);
    let action = Request::UpdateItem {
        item: item.id.clone(),
        patch: ItemPatch {
            autonomy: Some(AutonomyPatch::parse_list("review=none").unwrap()),
            ..Default::default()
        },
    };
    let question = asked_at(&h, 1, action).await;
    let baseline = format!("learning/static/{}/adaptive", item.repo.as_ref().unwrap());
    let before = {
        let mut store = h.ctx.store.lock().await;
        let original = store.kv_get(&baseline).unwrap().expect("recorded baseline");
        assert_ne!(original, "{}", "the baseline has a stage plan");
        // Rewriting an otherwise identical plan would overwrite this sentinel.
        store.kv_set(&baseline, "{}").unwrap();
        store.kv_prefix("learning/").unwrap()
    };

    reconcile(&h).await;

    assert!(stored(&h, &question.id).await.is_open());
    assert_eq!(
        h.item(&item.id).await.autonomy.review,
        ReviewLevel::Standard
    );
    let after = h.ctx.store.lock().await.kv_prefix("learning/").unwrap();
    assert_eq!(
        after, before,
        "reconciliation must not plan unapproved stages"
    );
}

async fn recorded_lesson(h: &Harness) -> LessonId {
    let draft = LessonDraft {
        kind: LessonKind::Practice,
        text: "Use the repo check command.".into(),
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: None,
        item: None,
    };
    match h.cli(Request::RecordLesson(draft)).await {
        Ok(Reply::Lesson(lesson)) => lesson.id,
        other => panic!("a lesson: {other:?}"),
    }
}

fn edit(lesson: &LessonId, pinned: Option<bool>) -> Request {
    Request::UpdateLesson {
        lesson: lesson.clone(),
        patch: LessonPatch {
            pinned,
            ..Default::default()
        },
    }
}

/// An edit also confirms its lesson, so matching fields do not settle it.
#[tokio::test]
async fn a_lesson_edit_that_matches_the_lesson_stays() {
    let h = harness(AetherMode::Dedicated).await;
    let lesson = recorded_lesson(&h).await;
    let question = asked_no_op(&h, edit(&lesson, Some(false))).await;

    reconcile(&h).await;

    assert!(stored(&h, &question.id).await.is_open());
}

#[tokio::test]
async fn an_empty_lesson_edit_is_refused_and_a_stored_one_closes() {
    let h = harness(AetherMode::Dedicated).await;
    let lesson = recorded_lesson(&h).await;
    deliver(&h, 1, user("grant requested merges")).await;
    let empty = cited(edit(&lesson, None), 1, "grant requested merges");
    assert!(h.orchestrator(empty).await.is_err());
    assert!(h.ctx.store.lock().await.questions(true).unwrap().is_empty());

    let question = asked_no_op(&h, edit(&lesson, Some(true))).await;
    let key = format!("authority_confirmation:{}", question.id);
    {
        let mut store = h.ctx.store.lock().await;
        let saved = store.kv_get(&key).unwrap().unwrap();
        assert!(saved.contains(r#""pinned":true"#), "{saved}");
        let saved = saved.replace(r#""pinned":true"#, "");
        store.kv_set(&key, &saved).unwrap();
    }
    reconcile(&h).await;

    let reason = closed_with(&h, &question.id).await;
    assert!(reason.contains("can no longer be applied"), "{reason}");
}

#[tokio::test]
async fn the_orchestrators_own_ask_user_question_stays() {
    let h = harness(AetherMode::Dedicated).await;
    let orchestrator = AetherAgentId::parse(ORCHESTRATOR).unwrap();
    let question = aether_ask(&h, &orchestrator, 3).await;

    reconcile(&h).await;

    assert!(stored(&h, &question.id).await.is_open(), "it is revived");
}

/// A delivered item whose merge waits on the operator's confirmation.
async fn awaiting_merge(h: &Harness, gh: &FakeGh) -> (QueueItemId, QuestionId, String) {
    let (item, head) = shipped(h).await;
    gh.show(&head, "MERGEABLE", green());
    let asked = merge_of(h.orchestrator(request_merge(&item)).await);
    let MergeAuthority::Confirmed { question, .. } = asked.authority else {
        panic!("asked: {asked:?}")
    };
    reconcile(h).await;
    assert!(stored(h, &question).await.is_open(), "it still needs them");
    (item.id, question, head)
}

/// The confirmation of `item` closed without merging or claiming a yes.
async fn withdrawn_merge(h: &Harness, gh: &FakeGh, item: &QueueItemId, q: &QuestionId) -> String {
    let reason = closed_with(h, q).await;
    let merge = h.ctx.store.lock().await.merges_for_item(item).unwrap();
    assert!(
        matches!(merge[0].state, MergeState::Refused { .. }),
        "{merge:?}"
    );
    assert!(merge_calls(gh).is_empty(), "closing merges nothing");
    reason
}

#[tokio::test]
async fn a_merge_made_outside_archon_closes_its_confirmation() {
    for (actor, said) in [
        (Some("someone"), "merged outside"),
        (None, "closed unmerged"),
    ] {
        let (h, gh) = delivering(Config::default()).await;
        let (item, question, _) = awaiting_merge(&h, &gh).await;

        gh.finish_queued(actor);
        reconcile(&h).await;

        let reason = withdrawn_merge(&h, &gh, &item, &question).await;
        assert!(reason.contains(said), "{reason}");
    }
}

#[tokio::test]
async fn a_moved_head_closes_a_merge_confirmation() {
    let (h, gh) = delivering(Config::default()).await;
    let (item, question, _) = awaiting_merge(&h, &gh).await;

    gh.show(&"0".repeat(40), "MERGEABLE", green());
    reconcile(&h).await;

    let reason = withdrawn_merge(&h, &gh, &item, &question).await;
    assert!(reason.contains("head moved"), "{reason}");
}

#[tokio::test]
async fn a_requeued_item_closes_its_merge_confirmation() {
    let (h, gh) = delivering(Config::default()).await;
    let (item, question, _) = awaiting_merge(&h, &gh).await;

    h.cli(retry(&item)).await.expect("retry");
    reconcile(&h).await;

    let reason = withdrawn_merge(&h, &gh, &item, &question).await;
    assert!(reason.starts_with("withdrawn: "), "{reason}");
}

#[tokio::test]
async fn a_local_branch_merged_by_hand_closes_its_confirmation() {
    let h = Harness::new().await;
    let (item, _, head) = crate::local_merge::delivered_locally(&h).await;
    let asked = merge_of(h.orchestrator(request_merge(&item)).await);
    let MergeAuthority::Confirmed { question, .. } = asked.authority else {
        panic!("asked: {asked:?}")
    };
    reconcile(&h).await;
    assert!(stored(&h, &question).await.is_open());

    git(&h.repo, &["merge", "--quiet", "--ff-only", &head]);
    reconcile(&h).await;

    let reason = closed_with(&h, &question).await;
    assert!(reason.contains("already holds"), "{reason}");
}

fn retry(item: &QueueItemId) -> Request {
    Request::RetryItem {
        autonomy: None,
        item: item.clone(),
        model_plan: None,
        model_reasons: None,
        fresh: false,
        brief_append: None,
        stage_timeouts: Default::default(),
    }
}

async fn ask(h: &Harness, item: Option<&QueueItemId>) -> Question {
    let request = Request::AskOperator {
        text: "Which way?".into(),
        item: item.cloned(),
        options: Vec::new(),
        caller: Some(AetherAgentId::parse(ORCHESTRATOR).unwrap()),
    };
    match h.orchestrator(request).await {
        Ok(Reply::Question(question)) => question,
        other => panic!("a question: {other:?}"),
    }
}

#[tokio::test]
async fn a_question_about_a_cancelled_and_requeued_item_closes() {
    let h = Harness::new().await;
    let item = h.enqueue("asked about").await;
    let other = h.enqueue("left alone").await;
    let stale = ask(&h, Some(&item.id)).await;
    let current = ask(&h, Some(&other.id)).await;
    let general = ask(&h, None).await;
    let cancel = Request::CancelItem {
        item: item.id.clone(),
        reason: None,
    };
    h.cli(cancel).await.expect("cancel");
    h.cli(retry(&item.id)).await.expect("requeue");
    let after = ask(&h, Some(&item.id)).await;

    reconcile(&h).await;

    let reason = closed_with(&h, &stale.id).await;
    assert!(reason.contains("cancelled"), "{reason}");
    for kept in [current, general, after] {
        assert!(stored(&h, &kept.id).await.is_open(), "{kept:?}");
    }
}

async fn aether_ask(h: &Harness, agent: &AetherAgentId, seq: u64) -> Question {
    let asked = AetherQuestionRef {
        agent: agent.clone(),
        seq,
    };
    archon_daemon::feed::aether_question(&h.ctx, asked, "Which?", None)
        .await
        .unwrap()
        .expect("recorded")
}

#[tokio::test]
async fn an_ask_user_question_closes_once_its_agent_ends() {
    let h = Harness::new().await;
    h.enqueue("work").await;
    h.dispatch().await;
    let lead = h.running().await[0].aether_agent.clone().expect("agent");
    let question = aether_ask(&h, &lead, 7).await;
    reconcile(&h).await;
    assert!(stored(&h, &question.id).await.is_open(), "it still waits");

    h.backend.kill(&lead);
    reconcile(&h).await;

    let reason = closed_with(&h, &question.id).await;
    assert!(reason.contains("has ended"), "{reason}");
}

fn withdraw(question: &QuestionId, caller: &str) -> Request {
    Request::WithdrawQuestion {
        question: question.clone(),
        reason: "the item was requeued".into(),
        caller: Some(AetherAgentId::parse(caller).unwrap()),
    }
}

#[tokio::test]
async fn the_orchestrator_withdraws_its_own_question_and_no_confirmation() {
    let (h, gh) = delivering(Config::default()).await;
    let (_, merge, _) = awaiting_merge(&h, &gh).await;
    let own = ask(&h, None).await;

    assert!(
        h.orchestrator(withdraw(&merge, ORCHESTRATOR))
            .await
            .is_err()
    );
    assert!(h.cli(withdraw(&own.id, "agt_other")).await.is_err());
    h.orchestrator(withdraw(&own.id, ORCHESTRATOR))
        .await
        .expect("its own question");

    let reason = closed_with(&h, &own.id).await;
    assert!(reason.contains("the item was requeued"), "{reason}");
    assert!(stored(&h, &merge).await.is_open());
    assert!(merge_calls(&gh).is_empty(), "{PR_ONE} stays unmerged");
}

#[tokio::test]
async fn the_orchestrator_cannot_withdraw_an_authority_confirmation() {
    let h = harness(AetherMode::Dedicated).await;
    let question = asked_confirmation(&h).await;

    let refused = h.orchestrator(withdraw(&question.id, ORCHESTRATOR)).await;

    assert!(refused.is_err(), "{refused:?}");
    assert!(stored(&h, &question.id).await.is_open());
}

#[tokio::test]
async fn the_orchestrator_cannot_withdraw_another_agents_question() {
    let h = Harness::new().await;
    let request = Request::AskOperator {
        text: "Mine?".into(),
        item: None,
        options: Vec::new(),
        caller: Some(AetherAgentId::parse("agt_other").unwrap()),
    };
    let theirs = match h.cli(request).await {
        Ok(Reply::Question(question)) => question,
        other => panic!("a question: {other:?}"),
    };

    let refused = h.orchestrator(withdraw(&theirs.id, ORCHESTRATOR)).await;

    assert!(refused.is_err(), "{refused:?}");
    assert!(stored(&h, &theirs.id).await.is_open());
}
