use super::*;
use archon_pipeline::child_brief::REVIEW_VERDICT_JSON;

#[tokio::test]
async fn verdict_format_regression_restates_a_contradiction_then_accepts_json() {
    let (h, gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap().clone();
    let (reviewer, refusal) = admit_reviewer(&h, &stage, &lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let committed = change(&workspace);
    let head = committed["commit"].as_str().unwrap();
    let conflicting =
        format!("REVIEW VERDICT: **Round 1 verdict: Incomplete**\n## Verdict: PASS\nHead: {head}");
    executor::reviewer_message(&h.ctx, &lead, &reviewer, 1, &conflicting)
        .await
        .unwrap();
    let notes = notes_for(&h, &reviewer);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains(REVIEW_VERDICT_JSON), "{notes:?}");

    let pass = passing_verdict(&committed["commit"], None, Vec::new());
    let message = format!("REVIEW VERDICT: ~~~JSON\n{pass}\n~~~");
    executor::reviewer_message(&h.ctx, &lead, &reviewer, 2, &message)
        .await
        .unwrap();
    assert_eq!(notes_for(&h, &reviewer), notes);
    h.backend.complete_delegated(&reviewer, pass);
    let outcome = finish_with_ship(committed, Some(pass_by(&[reviewer])));
    h.settle_running(|_| outcome.clone()).await;
    assert!(delivered_summary(&h, &item).await.contains("REVIEW: pass"));
    assert!(gh.created().1.contains("REVIEW: pass"));
}

#[tokio::test]
async fn verdict_format_regression_counts_an_approval_in_markdown() {
    let (h, _, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap().clone();
    let (reviewer, refusal) = admit_reviewer(&h, &stage, &lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let committed = change(&workspace);
    let head = committed["commit"].as_str().unwrap();
    let summary = format!(
        "Reviewed the change.\n\n**Round 1 verdict: Approve, 0 blockers.**\n- **Head:** `{head}`"
    );
    let message = format!("REVIEW VERDICT: {summary}");
    executor::reviewer_message(&h.ctx, &lead, &reviewer, 1, &message)
        .await
        .unwrap();
    assert!(notes_for(&h, &reviewer).is_empty());
    h.backend.complete_delegated_with(
        &reviewer,
        StageOutcome::Completed {
            summary,
            structured: None,
        },
    );
    let outcome = finish_with_ship(committed, Some(pass_by(&[reviewer])));
    h.settle_running(|_| outcome.clone()).await;
    assert!(delivered_summary(&h, &item).await.contains("REVIEW: pass"));
}
