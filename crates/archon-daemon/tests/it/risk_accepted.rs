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
        authority_feed(&h).await.len(),
        2,
        "the feed records both sets"
    );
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
    assert_eq!(authority_feed(&h).await.len(), 1);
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
