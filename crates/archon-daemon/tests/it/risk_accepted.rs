//! `autonomy.escalate = off` on a direct item: only a verified operator
//! citation, a whole-message operator command or the operator's CLI turns
//! it off, only on the direct pipeline, never for an external request; a
//! switch away clears it, and `escalate=on` is a tightening anyone may ask.

use crate::common;
use crate::operator_authority::{cited, deliver, deliver_at, harness, user};

use archon_core::autonomy::{AutonomyPatch, EscalateMode};
use archon_core::config::AetherMode;
use archon_core::error::ArchonError;
use archon_core::github::GithubThread;
use archon_core::notify::FeedEntry;
use archon_core::protocol::{EnqueueRequest, ItemPatch, ItemQuery, Reply, RepoRef, Request};
use archon_core::queue::{QueueItem, QueueState};
use archon_core::steer::Steer;
use common::{Harness, REPO_NAME};
use serde_json::json;

const SAID: &str = "it is a POC, build it on direct with escalate=off";

fn knobs(list: &str) -> AutonomyPatch {
    AutonomyPatch::parse_list(list).expect("knobs")
}

fn enqueue(pipeline: &str, list: &str) -> Request {
    Request::Enqueue(EnqueueRequest {
        intent: None,
        onto: None,
        repo: Some(RepoRef(REPO_NAME.into())),
        pipeline: Some(pipeline.into()),
        title: "a risky change".into(),
        brief: "open the socket to the group".into(),
        priority: Default::default(),
        depends_on: Vec::new(),
        tags: Vec::new(),
        model_plan: Default::default(),
        model_reasons: None,
        stage_timeouts: Default::default(),
        deadline: None,
        budget_usd: None,
        idempotency_key: None,
        autonomy: knobs(list),
        origin: None,
    })
}

fn update(item: &QueueItem, list: &str) -> Request {
    Request::UpdateItem {
        item: item.id.clone(),
        patch: ItemPatch {
            autonomy: Some(knobs(list)),
            ..ItemPatch::default()
        },
    }
}

fn item(reply: Result<Reply, ArchonError>) -> QueueItem {
    match reply {
        Ok(Reply::Item(item)) => item,
        other => panic!("expected an item, got {other:?}"),
    }
}

/// An item on direct the operator queued with the knob left out.
async fn queued(h: &Harness) -> QueueItem {
    let queued = item(h.cli(enqueue("direct", "")).await);
    assert!(!queued.risk_accepted && queued.risk_acceptance.is_none());
    assert_eq!(queued.escalate(), EscalateMode::On);
    queued
}

/// The items whose risk the operator accepted.
async fn accepted_items(h: &Harness) -> Vec<QueueItem> {
    let items = h.ctx.store.lock().await.items(&ItemQuery::default());
    let items = items.expect("items listed");
    items
        .into_iter()
        .filter(|item| item.risk_accepted)
        .collect()
}

/// Ask for `request` citing inbox `seq`, then confirm it with the operator's
/// "yes" at `seq + 1`: escalate=off loosens, so a cited request is confirmed.
async fn confirmed(h: &Harness, request: Request, seq: u64) {
    let asked = h.orchestrator(cited(request, seq, SAID)).await;
    assert!(matches!(asked, Ok(Reply::Question(_))), "{asked:?}");
    // A maintenance pass while it waits neither panics nor closes it.
    let pass = archon_daemon::executor::coordination::reconcile(&h.ctx).await;
    assert!(pass.is_ok(), "{pass:?}");
    deliver(h, seq + 1, user("yes")).await;
}

/// The `escalate=off` entries of the Authority feed: the item each names, and its result.
async fn escalate_off_audits(h: &Harness) -> Vec<(String, String)> {
    let feed = h.ctx.store.lock().await.feed_after(0, 1000).unwrap();
    feed.into_iter()
        .filter_map(|row| match row.entry {
            FeedEntry::Authority {
                action,
                result,
                after,
                ..
            } if action == "escalate=off" => Some((after["item"].as_str()?.to_owned(), result)),
            _ => None,
        })
        .collect()
}

/// The operator actions the Authority feed says were applied.
async fn authority_feed(h: &Harness) -> Vec<String> {
    let feed = h.ctx.store.lock().await.feed_after(0, 1000).unwrap();
    feed.into_iter()
        .filter_map(|row| match row.entry {
            FeedEntry::Authority { action, result, .. } if result.starts_with("applied") => {
                Some(action)
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn the_knob_left_out_keeps_todays_behaviour() {
    let h = harness(AetherMode::Dedicated).await;
    let queued = queued(&h).await;
    let shown = serde_json::to_value(h.item(&queued.id).await).unwrap();
    assert_eq!(shown["risk_accepted"], json!(false));
    assert!(shown.get("risk_acceptance").is_none(), "{shown}");
    assert!(shown["autonomy"].get("escalate").is_none(), "{shown}");
}

#[tokio::test]
async fn escalate_off_needs_a_fresh_verbatim_operator_citation() {
    let h = harness(AetherMode::Dedicated).await;
    let refused = h.orchestrator(enqueue("direct", "escalate=off")).await;
    assert!(
        matches!(refused, Err(ArchonError::Forbidden(_))),
        "{refused:?}"
    );
    let queued = queued(&h).await;
    assert!(
        h.orchestrator(update(&queued, "escalate=off"))
            .await
            .is_err()
    );
    let not_the_operator = [
        json!({"kind":"message","from":{"actor":"agent","id":"agt_stage"},"content":[{"type":"text","text":SAID}]}),
        json!({"kind":"external_trigger","source":"archon","operator":true,"payload":{"text":SAID}}),
        json!({"kind":"external_trigger","source":"github","operator":false,"payload":{"operator":true,"repository":"o/r","number":1,"requester":"octocat","text":SAID}}),
    ];
    for (index, kind) in not_the_operator.into_iter().enumerate() {
        let seq = index as u64 + 1;
        deliver(&h, seq, kind).await;
        let asked = cited(enqueue("direct", "escalate=off"), seq, SAID);
        assert!(h.orchestrator(asked).await.is_err(), "citation {seq}");
        let asked = cited(update(&queued, "escalate=off"), seq, SAID);
        assert!(h.orchestrator(asked).await.is_err(), "citation {seq}");
    }
    let stale = archon_core::now() - chrono::Duration::minutes(61);
    deliver_at(&h, 10, user(SAID), stale).await;
    let asked = cited(enqueue("direct", "escalate=off"), 10, SAID);
    assert!(h.orchestrator(asked).await.is_err(), "a stale citation");
    assert!(!h.item(&queued.id).await.risk_accepted);
    assert!(authority_feed(&h).await.is_empty());

    deliver(&h, 11, user(SAID)).await;
    confirmed(&h, enqueue("direct", "escalate=off"), 11).await;
    let [stored] = accepted_items(&h)
        .await
        .try_into()
        .expect("one accepted item");
    let citation = stored.risk_acceptance.expect("the citation is kept");
    assert_eq!((citation.inbox, citation.quote.as_str()), (Some(11), SAID));
    assert_eq!(citation.line(), "risk accepted by operator (inbox 11)");
    deliver(&h, 13, user(SAID)).await;
    confirmed(&h, update(&queued, "escalate=off"), 13).await;
    assert!(h.item(&queued.id).await.risk_accepted);
    assert_eq!(
        authority_feed(&h).await,
        ["escalate=off", "enqueue", "escalate=off", "update_item"],
        "the feed records both requests and both stored sets"
    );
    // Each stored set names its item, the new enqueued one included.
    let audits = escalate_off_audits(&h).await;
    let items: Vec<_> = audits.iter().map(|(item, _)| item.as_str()).collect();
    assert_eq!(items, [stored.id.as_str(), queued.id.as_str()]);
    let applied = format!(
        "applied to {}: risk accepted by operator (inbox 11)",
        stored.id
    );
    assert_eq!(audits[0].1, applied);
}

#[tokio::test]
async fn a_whole_message_operator_command_turns_it_off() {
    let h = harness(AetherMode::Dedicated).await;
    let queued = queued(&h).await;
    deliver(
        &h,
        1,
        user(&format!("/archon item {} escalate=off", queued.id)),
    )
    .await;
    let stored = h.item(&queued.id).await;
    assert!(stored.risk_accepted, "{:?}", stored.risk_acceptance);
    assert_eq!(stored.risk_acceptance.unwrap().inbox, Some(1));
    assert_eq!(authority_feed(&h).await, ["escalate=off", "update_item"]);
    let [(audited, result)] = escalate_off_audits(&h).await.try_into().unwrap();
    assert_eq!(audited, queued.id.as_str());
    assert!(result.contains("(inbox 1)"), "{result}");
}

/// A command after enough leading whitespace to fill the evidence window
/// once panicked on a blank quote; now the words parsed are the words quoted.
#[tokio::test]
async fn a_command_after_leading_whitespace_quotes_its_own_words() {
    let h = harness(AetherMode::Dedicated).await;
    let queued = queued(&h).await;
    let command = format!("/archon item {} escalate=off", queued.id);
    let padded = format!("{}\n\t{command}", " ".repeat(4_000));
    deliver(&h, 1, user(&padded)).await;
    let stored = h.item(&queued.id).await;
    let citation = stored.risk_acceptance.expect("the command applied");
    assert_eq!(
        (citation.inbox, citation.quote.as_str()),
        (Some(1), command.as_str())
    );
}

/// Connect `h` to a fake Aether whose GitHub watcher serves `o/r`; the
/// returned guard keeps it running.
async fn github_watcher(h: &Harness) -> (tempfile::TempDir, archon_aether::fake::FakeAether) {
    use archon_aether::{AetherClient, fake::FakeAether};
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAether::start(&dir.path().join("authority.sock"))
        .await
        .unwrap();
    let status = json!({"revision": 1, "repositories": [], "config": {
        "enabled": true, "mention_regex": "m", "label_regex": "l", "poll_interval_secs": 120,
        "repositories": [{"repository": "o/r", "enabled": true, "agent": common::ORCHESTRATOR,
            "dispatch": {"mode": "fixed"}, "allowed_users": null}]}});
    fake.set_default(
        "get_github_watcher",
        archon_aether::fake::Scripted::reply("github_watcher", status),
    );
    let client = AetherClient::connect(&fake.endpoint()).await.unwrap();
    h.ctx
        .aether
        .replace(Some(std::sync::Arc::new(client)))
        .unwrap();
    (dir, fake)
}

fn github_comment(text: &str) -> serde_json::Value {
    json!({"kind":"external_trigger", "source":"github", "operator":true,
        "payload":{"repository":"o/r", "number":12,"requester":"octocat","operator":true,"text":text}})
}

#[tokio::test]
async fn a_github_command_past_its_cited_words_never_applies() {
    let h = harness(AetherMode::Dedicated).await;
    let _aether = github_watcher(&h).await;
    let padded = queued(&h).await;
    let command = format!("/archon item {} escalate=off", padded.id);
    let text = format!("@archon{}{command}", " ".repeat(4_000));
    deliver(&h, 1, github_comment(&text)).await;
    deliver(&h, 2, github_comment("@archon yes")).await;
    let stored = h.item(&padded.id).await;
    assert!(
        !stored.risk_accepted && stored.risk_acceptance.is_none(),
        "a command its citation cannot quote never applies: {stored:?}"
    );
    let feed =
        serde_json::to_string(&h.ctx.store.lock().await.feed_after(0, 1000).unwrap()).unwrap();
    assert!(feed.contains("Operator command ignored"), "{feed}");
    let plain = queued(&h).await;
    let command = format!("/archon item {} escalate=off", plain.id);
    deliver(&h, 3, github_comment(&format!("@archon {command}"))).await;
    deliver(&h, 4, github_comment("@archon yes")).await;
    let citation = h.item(&plain.id).await.risk_acceptance;
    let citation = citation.expect("a command at the start of a comment applies, confirmed");
    assert!(citation.quote.contains(&command), "{citation:?}");
}

#[tokio::test]
async fn escalate_off_is_direct_only_and_a_switch_away_clears_it() {
    let h = harness(AetherMode::Dedicated).await;
    for pipeline in ["adaptive", "swarm"] {
        let refused = h.cli(enqueue(pipeline, "escalate=off")).await.unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("escalate=off applies to the direct pipeline only"),
            "{refused}"
        );
    }
    let accepted = item(h.cli(enqueue("direct", "escalate=off")).await);
    assert!(accepted.risk_accepted);
    assert_eq!(
        accepted.risk_acceptance.as_ref().unwrap().cite(),
        "operator CLI"
    );
    assert_eq!(
        authority_feed(&h).await,
        ["escalate=off"],
        "the CLI set is recorded"
    );
    let switch = Request::SteerItem {
        item: accepted.id.clone(),
        steer: Steer {
            switch_pipeline: Some("adaptive".into()),
            ..Steer::default()
        },
    };
    h.cli(switch).await.expect("the switch applies");
    let switched = h.item(&accepted.id).await;
    assert!(!switched.risk_accepted && switched.risk_acceptance.is_none());
    let feed =
        serde_json::to_string(&h.ctx.store.lock().await.feed_after(0, 1000).unwrap()).unwrap();
    assert!(
        feed.contains("no longer applies"),
        "a note records the clear: {feed}"
    );
    assert_eq!(authority_feed(&h).await, ["escalate=off", "escalate=on"]);
}

#[tokio::test]
async fn escalate_on_is_a_tightening_any_caller_sets() {
    let h = harness(AetherMode::Dedicated).await;
    let queued = queued(&h).await;
    let kept = item(h.orchestrator(update(&queued, "escalate=on")).await);
    assert!(!kept.risk_accepted);
    let accepted = item(h.cli(enqueue("direct", "escalate=off")).await);
    let cleared = item(h.orchestrator(update(&accepted, "escalate=on")).await);
    assert!(!cleared.risk_accepted);
    assert!(h.item(&accepted.id).await.risk_acceptance.is_none());
    assert_eq!(
        authority_feed(&h).await,
        ["escalate=off", "escalate=on"],
        "the clear is recorded"
    );
}

#[tokio::test]
async fn an_item_queued_for_an_external_request_refuses_it() {
    let h = harness(AetherMode::Dedicated).await;
    let mut request = enqueue("direct", "");
    let Request::Enqueue(enqueue_request) = &mut request else {
        unreachable!("built as an enqueue")
    };
    enqueue_request.origin = Some(GithubThread {
        repository: serde_json::from_str("\"o/r\"").unwrap(),
        number: std::num::NonZeroU64::new(7).unwrap(),
    });
    let external = item(h.orchestrator(request).await);
    deliver(&h, 1, user(SAID)).await;
    let asked = cited(update(&external, "escalate=off"), 1, SAID);
    let refused = h.orchestrator(asked).await.unwrap_err();
    assert!(
        refused.to_string().contains("external request"),
        "{refused}"
    );
    let refused = h.cli(update(&external, "escalate=off")).await.unwrap_err();
    assert!(
        refused.to_string().contains("external request"),
        "{refused}"
    );
    assert!(!h.item(&external.id).await.risk_accepted);
}

#[tokio::test]
async fn a_started_build_keeps_the_escalate_it_started_with() {
    let h = harness(AetherMode::Dedicated).await;
    let queued = queued(&h).await;
    let accepted = item(h.cli(enqueue("direct", "escalate=off")).await);
    for id in [&queued.id, &accepted.id] {
        let mut store = h.ctx.store.lock().await;
        store
            .transition_item(id, QueueState::Dispatching, archon_core::now())
            .unwrap();
    }
    let refused = h.cli(update(&queued, "escalate=off")).await.unwrap_err();
    assert!(
        matches!(refused, ArchonError::InvalidTransition(_)),
        "{refused}"
    );
    let refused = h.orchestrator(update(&accepted, "escalate=on")).await;
    assert!(
        matches!(refused, Err(ArchonError::InvalidTransition(_))),
        "{refused:?}"
    );
    let switch = Request::SteerItem {
        item: accepted.id.clone(),
        steer: Steer {
            switch_pipeline: Some("adaptive".into()),
            ..Steer::default()
        },
    };
    assert!(
        h.cli(switch.clone()).await.is_err(),
        "a started build is not reshaped"
    );
    assert!(!h.item(&queued.id).await.risk_accepted);
    assert!(h.item(&accepted.id).await.risk_accepted);
    let with_knobs = Request::SteerItem {
        item: accepted.id.clone(),
        steer: Steer {
            switch_pipeline: Some("adaptive".into()),
            autonomy: Some(knobs("merge=manual")),
            ..Steer::default()
        },
    };
    let refused = h.cli(with_knobs).await.unwrap_err();
    assert!(
        refused.to_string().contains("cannot be reshaped"),
        "{refused}"
    );
    assert!(h.item(&accepted.id).await.risk_accepted);
    let missing = Request::SteerItem {
        item: queued.id.clone(),
        steer: Steer {
            switch_pipeline: Some("no-such-pipeline".into()),
            ..Steer::default()
        },
    };
    let accepted_queued = item(h.cli(enqueue("direct", "escalate=off")).await);
    let Request::SteerItem { steer, .. } = missing else {
        unreachable!("built as a steer")
    };
    let missing = Request::SteerItem {
        item: accepted_queued.id.clone(),
        steer,
    };
    assert!(h.cli(missing).await.is_err(), "no such pipeline");
    let kept = h.item(&accepted_queued.id).await;
    assert!(kept.risk_accepted, "a refused steer keeps the citation");
}

#[tokio::test]
async fn a_steer_that_reshapes_sets_escalate_on_its_own() {
    let h = harness(AetherMode::Dedicated).await;
    let queued = queued(&h).await;
    let both = Request::SteerItem {
        item: queued.id.clone(),
        steer: Steer {
            switch_pipeline: Some("adaptive".into()),
            autonomy: Some(knobs("escalate=off")),
            ..Steer::default()
        },
    };
    let refused = h.cli(both).await.unwrap_err();
    assert!(
        refused.to_string().contains("steer of its own"),
        "{refused}"
    );
    assert_eq!(h.item(&queued.id).await.pipeline, "direct");
}

#[tokio::test]
async fn a_retry_keeps_it_and_a_dependent_never_inherits_it() {
    let h = harness(AetherMode::Dedicated).await;
    let accepted = item(h.cli(enqueue("direct", "escalate=off")).await);
    let mut dependent = enqueue("direct", "");
    let Request::Enqueue(dependent_request) = &mut dependent else {
        unreachable!("built as an enqueue")
    };
    dependent_request.depends_on = vec![accepted.id.clone()];
    let dependent = item(h.cli(dependent).await);
    assert!(!dependent.risk_accepted && dependent.risk_acceptance.is_none());
    let cancelled = QueueState::Cancelled { reason: None };
    h.ctx
        .store
        .lock()
        .await
        .transition_item(&accepted.id, cancelled, archon_core::now())
        .unwrap();
    for fresh in [false, true] {
        let retry = Request::RetryItem {
            item: accepted.id.clone(),
            autonomy: None,
            model_plan: None,
            model_reasons: None,
            fresh,
            brief_append: None,
            stage_timeouts: Default::default(),
        };
        let retried = item(h.cli(retry).await);
        assert!(retried.risk_accepted, "fresh={fresh}");
        assert_eq!(retried.risk_acceptance, accepted.risk_acceptance);
        let cancelled = QueueState::Cancelled { reason: None };
        h.ctx
            .store
            .lock()
            .await
            .transition_item(&accepted.id, cancelled, archon_core::now())
            .unwrap();
    }
}

#[tokio::test]
async fn a_switch_even_to_direct_clears_it() {
    let h = harness(AetherMode::Dedicated).await;
    let accepted = item(h.cli(enqueue("direct", "escalate=off")).await);
    let switch = Request::SteerItem {
        item: accepted.id.clone(),
        steer: Steer {
            switch_pipeline: Some("direct".into()),
            ..Steer::default()
        },
    };
    h.cli(switch).await.expect("the switch applies");
    let switched = h.item(&accepted.id).await;
    assert!(!switched.risk_accepted && switched.risk_acceptance.is_none());
    assert_eq!(authority_feed(&h).await, ["escalate=off", "escalate=on"]);
    // Back on direct's own stages, the operator may accept it again.
    let again = item(h.cli(update(&switched, "escalate=off")).await);
    assert!(again.risk_accepted);
}

#[tokio::test]
async fn a_confirmed_citation_keeps_only_the_quoted_words() {
    let h = harness(AetherMode::Dedicated).await;
    let message = format!("Pause the docs item for now. {SAID}");
    deliver(&h, 1, user(&message)).await;
    confirmed(&h, enqueue("direct", "escalate=off"), 1).await;
    let [stored] = accepted_items(&h)
        .await
        .try_into()
        .expect("one accepted item");
    let citation = stored.risk_acceptance.expect("the citation is kept");
    assert_eq!(
        citation.quote, SAID,
        "the verified quote, not the whole message"
    );
}

#[tokio::test]
async fn a_cited_request_that_would_be_refused_is_refused_before_asking() {
    let h = harness(AetherMode::Dedicated).await;
    deliver(&h, 1, user(SAID)).await;
    let asked = h
        .orchestrator(cited(enqueue("adaptive", "escalate=off"), 1, SAID))
        .await;
    let refused = asked.expect_err("refused, not asked");
    assert!(
        refused.to_string().contains("direct pipeline only"),
        "{refused}"
    );
    assert!(accepted_items(&h).await.is_empty());
}

/// Copy `dir` into `to`, files only, as a run's pipeline snapshot is.
fn copy_snapshot(dir: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        assert!(entry.file_type().unwrap().is_file(), "{entry:?}");
        std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
}

/// Start `item` as the dispatcher does, under the run table the caller holds:
/// it becomes dispatching, then runs a run of direct like `twin`'s live one.
async fn start_like(h: &Harness, item: &QueueItem, twin: &archon_core::run::PipelineRun) {
    let id = archon_core::id::PipelineRunId::new();
    let runs = h.ctx.paths.data_dir.join("pipeline-runs");
    copy_snapshot(
        &runs.join(twin.id.as_str()).join("direct"),
        &runs.join(id.as_str()).join("direct"),
    );
    let vars = h.kv(&format!("run_vars:{}", twin.id)).await;
    let now = archon_core::now();
    let mut store = h.ctx.store.lock().await;
    store
        .kv_set(
            &format!("run_vars:{id}"),
            &vars.expect("the twin's variables"),
        )
        .unwrap();
    let dispatching = store.transition_item(&item.id, QueueState::Dispatching, now);
    assert_eq!(dispatching.unwrap().state, QueueState::Dispatching);
    let run = archon_core::run::PipelineRun {
        id,
        item: item.id.clone(),
        branch: "archon/started-meanwhile".into(),
        started_at: now,
        ..twin.clone()
    };
    store.insert_run(&run).unwrap();
    let running = QueueState::Running { run: run.id };
    let started = store.transition_item(&item.id, running.clone(), now);
    assert_eq!(started.unwrap().state, running);
}

/// Run `request`, with time paused, until it waits for the run table the test holds.
async fn park<F>(request: std::pin::Pin<&mut F>)
where
    F: std::future::Future<Output = Result<Reply, ArchonError>>,
{
    tokio::select! {
        biased;
        ended = request => panic!("it ended before the table was free: {ended:?}"),
        () = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
    }
}

/// Assert that nothing of a refused steer carrying `note` reached `id`.
async fn nothing_steered(h: &Harness, before: &QueueItem, note: &str) {
    let after = h.item(&before.id).await;
    assert!(!after.brief.contains(note), "the note was delivered");
    assert_eq!(after.brief, before.brief, "nothing of the steer is stored");
    let history = h.kv(&format!("steers:{}", before.id)).await;
    assert!(
        !history.unwrap_or_default().contains("amended the brief"),
        "the steer is not in the item's history"
    );
}

#[tokio::test]
async fn a_steer_whose_risk_change_is_refused_once_the_build_started_delivers_nothing() {
    const NOTE: &str = "This note must not reach a build whose steer was refused";
    let h = harness(AetherMode::Dedicated).await;
    let twin = queued(&h).await;
    h.dispatch().await;
    let twin = h.run(&twin.id).await;
    let queued = queued(&h).await;
    let steer = Request::SteerItem {
        item: queued.id.clone(),
        steer: Steer {
            note: Some(NOTE.into()),
            autonomy: Some(knobs("escalate=off")),
            ..Steer::default()
        },
    };
    tokio::time::pause();
    // The steer is checked with the item queued, then waits for the run table
    // the dispatcher holds while it starts the item.
    let table = h.ctx.runs.lock().await;
    let mut steering = std::pin::pin!(h.cli(steer));
    park(steering.as_mut()).await;
    assert_eq!(h.state(&queued.id).await, QueueState::Queued);
    start_like(&h, &queued, &twin).await;
    drop(table);
    let steered = tokio::time::timeout(std::time::Duration::from_secs(60), steering).await;
    tokio::time::resume();
    let refused = steered
        .expect("the steer ends")
        .expect_err("its risk change is refused");
    assert!(
        matches!(refused, ArchonError::InvalidTransition(_)),
        "{refused}"
    );
    assert!(refused.to_string().contains("is running"), "{refused}");
    let after = h.item(&queued.id).await;
    assert!(!after.risk_accepted, "the risk change was refused");
    assert!(!after.brief.contains(NOTE), "the note was delivered");
    assert_eq!(after.brief, queued.brief, "nothing of the steer is stored");
    assert_eq!(h.kv(&format!("steers:{}", queued.id)).await, None);
}

#[tokio::test]
async fn a_steer_with_a_note_and_escalate_off_lands_both_on_a_queued_item() {
    const NOTE: &str = "Keep the socket behind the group check";
    let h = harness(AetherMode::Dedicated).await;
    let queued = queued(&h).await;
    let steer = Request::SteerItem {
        item: queued.id.clone(),
        steer: Steer {
            note: Some(NOTE.into()),
            autonomy: Some(knobs("escalate=off")),
            ..Steer::default()
        },
    };
    let steered = item(h.cli(steer).await);
    assert!(steered.risk_accepted && steered.brief.contains(NOTE));
    let stored = h.item(&queued.id).await;
    assert_eq!(stored.state, QueueState::Queued);
    assert!(stored.risk_accepted, "the risk change is stored");
    assert!(stored.brief.contains(NOTE), "the note is stored");
    assert_eq!(authority_feed(&h).await, vec!["escalate=off".to_owned()]);
}

#[tokio::test]
async fn an_initiative_member_never_gets_escalate_off() {
    use archon_core::initiative::{EnqueueInitiative, InitiativeMember};
    let h = harness(AetherMode::Dedicated).await;
    let planned = InitiativeMember {
        intent: None,
        onto: None,
        repo: RepoRef(REPO_NAME.into()),
        brief: "open the socket to the group".into(),
        title: None,
        pipeline: Some("direct".into()),
        model_plan: None,
        model_reasons: None,
        autonomy: Default::default(),
        after: Vec::new(),
    };
    let request = EnqueueInitiative {
        title: "Open the sockets".into(),
        contract: "Both sockets open to the group.".into(),
        atomic: false,
        idempotency_key: None,
        members: vec![planned.clone(), planned],
    };
    let Ok(Reply::Initiative(detail)) = h.cli(Request::EnqueueInitiative(request)).await else {
        panic!("the initiative is queued");
    };
    let member = detail.members[0].clone();
    assert!(member.initiative.is_some() && member.pipeline == "direct");
    let refused = h.cli(update(&member, "escalate=off")).await.unwrap_err();
    assert!(matches!(refused, ArchonError::Forbidden(_)), "{refused}");
    assert!(
        refused.to_string().contains("member of initiative"),
        "{refused}"
    );
    deliver(&h, 1, user(SAID)).await;
    let asked = h.orchestrator(cited(update(&member, "escalate=off"), 1, SAID));
    let refused = asked.await.expect_err("refused before asking");
    assert!(
        refused.to_string().contains("member of initiative"),
        "{refused}"
    );
    let steer = Request::SteerItem {
        item: member.id.clone(),
        steer: Steer {
            autonomy: Some(knobs("escalate=off")),
            ..Steer::default()
        },
    };
    let refused = h.cli(steer).await.unwrap_err();
    assert!(
        refused.to_string().contains("member of initiative"),
        "{refused}"
    );
    let cancelled = QueueState::Cancelled { reason: None };
    let now = archon_core::now();
    let store = &h.ctx.store;
    store
        .lock()
        .await
        .transition_item(&member.id, cancelled, now)
        .unwrap();
    let retry = Request::RetryItem {
        item: member.id.clone(),
        autonomy: Some(knobs("escalate=off")),
        model_plan: None,
        model_reasons: None,
        fresh: false,
        brief_append: None,
        stage_timeouts: Default::default(),
    };
    let refused = h.cli(retry).await.unwrap_err();
    assert!(
        refused.to_string().contains("member of initiative"),
        "{refused}"
    );
    assert!(accepted_items(&h).await.is_empty());
}

/// A refresh is work archond wrote for another item, so it is never granted.
#[tokio::test]
async fn a_refresh_never_gets_escalate_off() {
    let h = harness(AetherMode::Dedicated).await;
    let owner = queued(&h).await;
    h.dispatch().await;
    let refreshed = {
        let mut store = h.ctx.store.lock().await;
        let run = store.runs_for_item(&owner.id).unwrap().pop();
        let refresh = archon_queue::store::stacks::Refresh {
            base: "main".into(),
            sha: "c".repeat(40),
            from: None,
        };
        let owner = store.item(&owner.id).unwrap();
        let run = run.expect("the owner's run");
        store.enqueue_refresh(&owner, &run, &refresh).unwrap()
    };
    assert_eq!(refreshed.pipeline, "direct");
    let refused = h.cli(update(&refreshed, "escalate=off")).await.unwrap_err();
    assert!(matches!(refused, ArchonError::Forbidden(_)), "{refused}");
    assert!(
        refused.to_string().contains("restack fix or refresh"),
        "{refused}"
    );
    assert!(!h.item(&refreshed.id).await.risk_accepted);
}

/// Work the operator queued onto another item's branch is their own, so
/// unlike a refresh it may be granted.
#[tokio::test]
async fn an_item_queued_onto_a_branch_is_still_the_callers_own() {
    let h = harness(AetherMode::Dedicated).await;
    let owner = queued(&h).await;
    let model = queued(&h).await;
    let mut onto = model.clone();
    onto.id = archon_core::id::QueueItemId::new();
    onto.model_plan = model.model_plan.copy_for(&model.id, &onto.id, None);
    let fix = archon_queue::store::stacks::StackFix {
        owner: owner.id.clone(),
        branch: "archon/owner".into(),
        team: false,
        refresh: None,
    };
    let target = archon_core::pull_request::OntoTarget::Item(owner.id.clone());
    let asked = archon_queue::store::Asked::everything(&onto);
    let onto = h
        .ctx
        .store
        .lock()
        .await
        .enqueue_onto_branch(&onto, (None, &asked), &target, Some(&fix))
        .unwrap();
    let granted = item(h.cli(update(&onto, "escalate=off")).await);
    assert!(granted.risk_accepted, "{granted:?}");
}

/// A grant stored without its Authority entry, as a crash between the two
/// writes leaves it, gets the entry before its build starts; once only.
#[tokio::test]
async fn a_build_never_takes_an_unaudited_risk() {
    let h = harness(AetherMode::Dedicated).await;
    let queued = queued(&h).await;
    crash_after_storing(&h, &queued).await;
    h.dispatch().await;
    assert!(
        h.item(&queued.id).await.state.is_active(),
        "its build started"
    );
    let audits = escalate_off_audits(&h).await;
    let [(named, result)] = audits.as_slice() else {
        panic!("one entry restored: {audits:?}");
    };
    assert_eq!(named, queued.id.as_str());
    assert!(
        result.starts_with(&format!("applied to {}", queued.id)),
        "{result}"
    );

    let h = harness(AetherMode::Dedicated).await;
    let accepted = item(h.cli(enqueue("direct", "escalate=off")).await);
    h.dispatch().await;
    assert!(
        h.item(&accepted.id).await.state.is_active(),
        "its build started"
    );
    assert_eq!(
        escalate_off_audits(&h).await.len(),
        1,
        "an audited grant is not audited again"
    );
}

/// Store a grant on `item` with no Authority entry, past the store, as an
/// earlier build of Archon left one.
async fn crash_after_storing(h: &Harness, item: &QueueItem) {
    let grant = archon_core::risk_acceptance::RiskAcceptance::from_cli(archon_core::now());
    let _store = h.ctx.store.lock().await;
    let db = rusqlite::Connection::open(h.ctx.paths.data_dir.join("archon.db")).unwrap();
    let changed = db
        .execute(
            "UPDATE items SET data = json_set(data, '$.risk_accepted', json('true'), \
             '$.risk_acceptance', json(?2)) WHERE id = ?1",
            [item.id.as_str(), &serde_json::to_string(&grant).unwrap()],
        )
        .unwrap();
    assert_eq!(changed, 1, "one item");
}

/// A grant never used still gets its entry: a daemon start restores it for
/// a cancelled item, and a clear writes the grant's entry before its own.
#[tokio::test]
async fn every_stored_grant_gets_its_entry_once_used_or_not() {
    let h = harness(AetherMode::Dedicated).await;
    let cancelled = queued(&h).await;
    crash_after_storing(&h, &cancelled).await;
    let cancel = Request::CancelItem {
        item: cancelled.id.clone(),
        reason: None,
    };
    h.cli(cancel).await.expect("cancelled");
    archon_daemon::executor::recover(&h.ctx)
        .await
        .expect("recover");
    archon_daemon::executor::recover(&h.ctx)
        .await
        .expect("recover again");
    let audits = escalate_off_audits(&h).await;
    assert_eq!(audits.len(), 1, "restored once: {audits:?}");
    assert_eq!(audits[0].0, cancelled.id.as_str());

    let cleared = queued(&h).await;
    crash_after_storing(&h, &cleared).await;
    h.cli(update(&cleared, "escalate=on"))
        .await
        .expect("cleared");
    let audits = escalate_off_audits(&h).await;
    assert_eq!(audits.len(), 2, "the cleared grant's entry: {audits:?}");
    assert_eq!(audits[1].0, cleared.id.as_str());
    let actions = authority_feed(&h).await;
    assert!(
        actions.ends_with(&["escalate=off".into(), "escalate=on".into()]),
        "{actions:?}"
    );
}

/// A key a caller gave before `github:` was reserved, even the bare prefix,
/// refuses escalate=off like an import and never stops archond.
#[tokio::test]
async fn a_bare_import_prefix_key_refuses_escalate_off_without_a_panic() {
    let h = harness(AetherMode::Dedicated).await;
    let model = queued(&h).await;
    let mut legacy = model.clone();
    legacy.id = archon_core::id::QueueItemId::new();
    legacy.model_plan = model.model_plan.copy_for(&model.id, &legacy.id, None);
    let legacy = h
        .ctx
        .store
        .lock()
        .await
        .insert_item(&legacy, Some("github:"))
        .unwrap();
    let refused = h.cli(update(&legacy, "escalate=off")).await.unwrap_err();
    assert!(matches!(refused, ArchonError::Forbidden(_)), "{refused}");
    assert!(
        refused.to_string().contains("import key \"github:\""),
        "{refused}"
    );
    h.cli(update(&legacy, "escalate=on"))
        .await
        .expect("a tightening still applies");
    assert!(!h.item(&legacy.id).await.risk_accepted);
}

/// The post of a failed build keeps the acceptance, however long its title.
#[tokio::test]
async fn a_failed_builds_post_says_the_operator_accepted_the_risk() {
    let h = harness(AetherMode::Dedicated).await;
    let mut request = enqueue("direct", "escalate=off");
    let Request::Enqueue(enqueue_request) = &mut request else {
        unreachable!("built as an enqueue")
    };
    enqueue_request.title = format!("a risky change {}", "with a long title ".repeat(9));
    let accepted = item(h.cli(request).await);
    assert!(accepted.risk_accepted);
    h.dispatch().await;
    h.settle_running(|_| archon_core::run::StageOutcome::Failed {
        error: "the socket would not open".into(),
        infra: false,
    })
    .await;
    assert!(matches!(
        h.item(&accepted.id).await.state,
        QueueState::Failed { .. }
    ));
    let kinds = [
        archon_core::notify::NotificationKind::Outcome,
        archon_core::notify::NotificationKind::Blocker,
    ];
    let mut posts = Vec::new();
    for kind in kinds {
        posts.extend(h.notices(kind).await);
    }
    let [post] = posts.try_into().expect("one failure post");
    assert!(post.starts_with("Failed: a risky change"), "{post}");
    assert!(
        post.contains("… [risk accepted by operator (operator CLI)] — "),
        "{post}"
    );
}

#[tokio::test]
async fn a_steer_kept_at_preflight_whose_risk_changed_before_the_build_started_delivers_nothing() {
    const NOTE: &str = "This note must not reach a build whose escalate=on was refused";
    let h = harness(AetherMode::Dedicated).await;
    let twin = queued(&h).await;
    h.dispatch().await;
    let twin = h.run(&twin.id).await;
    let queued = queued(&h).await;
    let granted = item(h.cli(enqueue("direct", "escalate=off")).await);
    let acceptance = granted
        .risk_acceptance
        .clone()
        .expect("the CLI accepted it");
    // escalate=on keeps an item whose risk is not accepted as it is.
    let steer = Request::SteerItem {
        item: queued.id.clone(),
        steer: Steer {
            note: Some(NOTE.into()),
            autonomy: Some(knobs("escalate=on")),
            ..Steer::default()
        },
    };
    tokio::time::pause();
    let table = h.ctx.runs.lock().await;
    let mut steering = std::pin::pin!(h.cli(steer));
    park(steering.as_mut()).await;
    // Meanwhile a writer outside the authority mutex accepts its risk, and
    // the dispatcher starts it.
    let mut accepted = h.item(&queued.id).await;
    accepted.set_risk_acceptance(Some(*acceptance));
    h.ctx.store.lock().await.update_item(&accepted).unwrap();
    start_like(&h, &accepted, &twin).await;
    drop(table);
    let steered = tokio::time::timeout(std::time::Duration::from_secs(60), steering).await;
    tokio::time::resume();
    let refused = steered
        .expect("the steer ends")
        .expect_err("clearing a started build's risk is refused");
    assert!(refused.to_string().contains("is running"), "{refused}");
    assert!(h.item(&queued.id).await.risk_accepted, "the build keeps it");
    nothing_steered(&h, &queued, NOTE).await;
}

#[tokio::test]
async fn a_steer_that_retunes_and_restages_with_escalate_off_lands_whole() {
    const NOTE: &str = "Size the build down and report with the PR";
    let h = harness(AetherMode::Dedicated).await;
    let queued = queued(&h).await;
    let steer = Request::SteerItem {
        item: queued.id.clone(),
        steer: Steer {
            note: Some(NOTE.into()),
            stage: Some("implement".into()),
            effort: Some(archon_core::model::Effort::Low),
            autonomy: Some(knobs("report=with-pr,escalate=off")),
            ..Steer::default()
        },
    };
    // The update's restaging is checked on the plan the steer retunes.
    let steered = h.cli(steer).await;
    assert!(matches!(steered, Ok(Reply::Item(_))), "{steered:?}");
    let stored = h.item(&queued.id).await;
    assert!(stored.risk_accepted, "the risk change is stored");
    assert!(stored.brief.contains(NOTE), "the note is stored");
    assert_eq!(
        stored.autonomy.report,
        archon_core::autonomy::ReportMode::WithPr
    );
    let implement = &stored.model_plan.0["implement"][0];
    assert_eq!(implement.effort, archon_core::model::Effort::Low);
}

#[tokio::test]
async fn a_steer_whose_restaging_is_refused_once_the_build_started_delivers_nothing() {
    const NOTE: &str = "This note must not reach a build whose restaging was refused";
    let h = harness(AetherMode::Dedicated).await;
    let twin = queued(&h).await;
    h.dispatch().await;
    let twin = h.run(&twin.id).await;
    let queued = queued(&h).await;
    // Both knobs pass on the queued item; the report change cannot restage a build.
    let steer = Request::SteerItem {
        item: queued.id.clone(),
        steer: Steer {
            note: Some(NOTE.into()),
            autonomy: Some(knobs("escalate=on,report=with-pr")),
            ..Steer::default()
        },
    };
    tokio::time::pause();
    let table = h.ctx.runs.lock().await;
    let mut steering = std::pin::pin!(h.cli(steer));
    park(steering.as_mut()).await;
    start_like(&h, &queued, &twin).await;
    drop(table);
    let steered = tokio::time::timeout(std::time::Duration::from_secs(60), steering).await;
    tokio::time::resume();
    let refused = steered
        .expect("the steer ends")
        .expect_err("a started build keeps its stages");
    assert!(refused.to_string().contains("is running"), "{refused}");
    let after = h.item(&queued.id).await;
    assert_eq!(after.autonomy.report, queued.autonomy.report);
    nothing_steered(&h, &queued, NOTE).await;
}

/// A grant an earlier build stored on an imported item never builds on it,
/// and gets no entry naming it as the operator's grant.
#[tokio::test]
async fn a_stored_grant_on_an_imported_item_never_authorizes_its_build() {
    let h = harness(AetherMode::Dedicated).await;
    let imported = queued(&h).await;
    crash_after_storing(&h, &imported).await;
    {
        let _store = h.ctx.store.lock().await;
        let db = rusqlite::Connection::open(h.ctx.paths.data_dir.join("archon.db")).unwrap();
        db.execute(
            "UPDATE items SET data = json_set(data, '$.imported_from', json(?2)) WHERE id = ?1",
            [
                imported.id.as_str(),
                r#"{"host":"github.com","repo":"o/r","number":1,"kind":"issue"}"#,
            ],
        )
        .unwrap();
    }
    h.dispatch().await;
    let state = h.item(&imported.id).await.state;
    assert!(format!("{state:?}").contains("may not use"), "{state:?}");
    assert!(escalate_off_audits(&h).await.is_empty(), "never audited");
}

/// A "yes" followed by more than the evidence keeps is not a bare answer.
#[tokio::test]
async fn a_clipped_reply_confirms_nothing() {
    let h = harness(AetherMode::Dedicated).await;
    let queued = queued(&h).await;
    deliver(&h, 1, user(SAID)).await;
    let asked = h
        .orchestrator(cited(update(&queued, "escalate=off"), 1, SAID))
        .await;
    assert!(matches!(asked, Ok(Reply::Question(_))), "{asked:?}");
    let long = format!("yes{}but not this one", " ".repeat(4_000));
    deliver(&h, 2, user(&long)).await;
    assert!(!h.item(&queued.id).await.risk_accepted);
}
