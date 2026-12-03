use super::{running_onto, setup, ship_low, squash_merge};
use archon_core::queue::QueueState;
use serde_json::{Value, json};

async fn assert_refused(fields: Value, existing: bool, reason: &str) {
    let (h, gh, clone, _head) = setup().await;
    let item = running_onto(&h).await;
    let run = h.run(&item.id).await;
    squash_merge(&clone);
    gh.finish_queued(Some("owner"));
    if existing {
        gh.open(&run.branch, "release");
    }
    gh.list_with_fields(fields);

    ship_low(&h, &item).await;

    let QueueState::Failed { error, .. } = h.state(&item.id).await else {
        panic!("rerouted delivery must stop: {:?}", h.state(&item.id).await);
    };
    assert!(
        error.contains("BLOCKED:") && error.contains(reason),
        "{error}"
    );
    assert_eq!(gh.count("pr create"), usize::from(!existing));
    assert_eq!(gh.count("pr edit"), 0, "neither retargeted nor labelled");
    assert_eq!(gh.count("label create"), 0);
    let recorded = h.ctx.store.lock().await.run_pull_request(&run.id).unwrap();
    assert!(recorded.is_none(), "{recorded:?}");
    assert!(h.item(&item.id).await.onto.is_some());
}

#[tokio::test]
async fn an_existing_pr_needs_the_pushed_branch_in_the_same_head_repository() {
    for fields in [
        json!({"isCrossRepository": true, "headRepositoryOwner": {"login": "fork"}}),
        json!({"headRepositoryOwner": {"login": "fork"}}),
        json!({"isCrossRepository": true}),
        json!({"headRepository": null}),
    ] {
        assert_refused(fields, true, "head repository").await;
    }
    assert_refused(json!({"headRefName": "other"}), true, "other").await;
    assert_refused(json!({"headRefOid": "a".repeat(40)}), true, "pushed commit").await;
}

#[tokio::test]
async fn the_listing_after_create_must_prove_the_same_pr_identity() {
    assert_refused(
        json!({"url": "https://ghe.example/o/r/pull/1"}),
        false,
        "not in github.com/o/r",
    )
    .await;
    assert_refused(
        json!({"headRepositoryOwner": null}),
        false,
        "head repository",
    )
    .await;
    assert_refused(json!({"headRefOid": null}), false, "pushed commit").await;
    assert_refused(
        json!({"baseRefName": "release"}),
        false,
        "delivery requires `main`",
    )
    .await;
}
