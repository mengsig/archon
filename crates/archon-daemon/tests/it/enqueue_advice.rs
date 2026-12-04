use archon_core::autonomy::{AutonomyPatch, ReviewLevel};
use archon_core::protocol::{ClientFeatures, EnqueueNotice, Reply, Request};
use archon_core::queue::{Caps, QueueState};

use crate::common::{Harness, PIPELINE, REPO_NAME, enqueue_request};

#[tokio::test]
async fn direct_enqueues_advise_on_assessed_risk() {
    let h = Harness::new().await;
    for (title, brief, tag) in [
        (
            "Prevent lost updates",
            "Parallel requests can overwrite changes already saved by another requester.",
            "risk:elevated",
        ),
        (
            "Backfill account owners",
            "A wrong mapping would expose one customer's records to another.",
            "risk:critical",
        ),
    ] {
        let mut request = enqueue_request(REPO_NAME, "direct", title, Default::default());
        request.brief = brief.into();
        request.tags.push(tag.into());
        request.autonomy = AutonomyPatch {
            review: Some(ReviewLevel::None),
            ..Default::default()
        };
        let reply = h.cli(Request::Enqueue(request)).await.unwrap();
        let Reply::EnqueueAdvised {
            item,
            notices,
            budgets_off: false,
        } = reply
        else {
            panic!("{title}: {reply:?}");
        };
        assert_eq!(notices, [EnqueueNotice::DirectRisk], "{title}");
        assert!(notices[0].text().contains("adaptive"));
        assert_eq!((item.title.as_str(), item.brief.as_str()), (title, brief));
        assert_eq!(item.pipeline, "direct");
        assert_eq!(item.autonomy.review, ReviewLevel::None);
        assert_eq!(item.state, QueueState::Queued);
        assert_eq!(h.item(&item.id).await, *item);
    }
}

#[tokio::test]
async fn wording_and_coupled_fix_lists_do_not_trigger_advice() {
    let h = Harness::new().await;
    for (pipeline, title, brief, tags) in [
        (
            "direct",
            "Update the security banner",
            "Change the authorization help link to point at the current page.",
            vec![],
        ),
        (
            "direct",
            "Correct the retry flow",
            "1. Fix the retry button handler.\n2. Fix its state reset after the handler runs.",
            vec![],
        ),
        (
            PIPELINE,
            "Prevent lost updates",
            "Parallel requests can overwrite a record after reading the same version.",
            vec!["risk:elevated".into()],
        ),
    ] {
        let mut request = enqueue_request(REPO_NAME, pipeline, title, Default::default());
        request.brief = brief.into();
        request.tags = tags;
        let reply = h.cli(Request::Enqueue(request)).await.unwrap();
        let Reply::Item(item) = reply else {
            panic!("{title} on {pipeline}: {reply:?}");
        };
        assert_eq!(item.title, title);
        assert_eq!(item.brief, brief);
    }
}

#[tokio::test]
async fn notices_coexist_with_budget_advice_and_replay_on_the_same_item() {
    let h = Harness::new().await;
    let caps = Caps {
        budgets_enabled: false,
        ..Default::default()
    };
    h.cli(Request::SetCaps { caps }).await.unwrap();
    let mut request = enqueue_request(
        REPO_NAME,
        "direct",
        "Prevent lost updates",
        Default::default(),
    );
    request.brief = "Two simultaneous updates can discard a saved user change.".into();
    request.tags.push("risk:elevated".into());
    request.budget_usd = Some(3.0);
    request.idempotency_key = Some("advice-replay".into());
    let request = Request::Enqueue(request);
    let first = h.cli(request.clone()).await.unwrap();
    let replay = h.cli(request).await.unwrap();
    assert_eq!(first, replay);
    let Reply::EnqueueAdvised {
        item,
        notices,
        budgets_off: true,
    } = &first
    else {
        panic!("expected both types of advice: {first:?}");
    };
    assert_eq!(notices, &[EnqueueNotice::DirectRisk]);
    assert_eq!(item.budget_usd, Some(3.0));
    let wire = serde_json::to_value(&first).unwrap();
    assert_eq!(wire["data"]["id"], item.id.as_str());
    assert_eq!(serde_json::from_value::<Reply>(wire).unwrap(), first);
    assert_eq!(
        ClientFeatures::default().adapt_reply(first.clone()),
        Reply::ItemBudgetsOff(*item.clone())
    );
    assert_eq!(ClientFeatures::all().adapt_reply(first.clone()), first);
}
