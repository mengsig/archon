use super::*;
use crate::common::git;
use archon_pipeline::child_brief::REVIEW_VERDICT_JSON;

#[tokio::test]
async fn verdict_format_regression_restates_a_contradiction_then_accepts_json() {
    let (h, gh, item, stage, workspace) = setup_shipping_adaptive().await;
    let lead = stage.aether_agent.as_ref().unwrap().clone();
    let (reviewer, refusal) = admit_reviewer(&h, &stage, &lead, REVIEW_MODEL).await;
    assert_eq!(refusal, None);
    let committed = change(&workspace);
    let head = committed["commit"].as_str().unwrap();
    let incomplete = json!({"verdict": "incomplete", "head": head, "findings": []});
    let conflicting = format!(
        "REVIEW VERDICT: {incomplete}\n```text\nCheck output\n```\n## Verdict: PASS\nHead: {head}"
    );
    executor::reviewer_message(&h.ctx, &lead, &reviewer, 1, &conflicting)
        .await
        .unwrap();
    let notes = notes_for(&h, &reviewer);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(
        notes[0].matches(REVIEW_VERDICT_JSON).count(),
        1,
        "{notes:?}"
    );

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

#[tokio::test]
async fn verdict_format_regression_records_blockers_in_non_pass_json() {
    for word in ["fail", "incomplete"] {
        let (h, _, _, stage, workspace) = setup_shipping_adaptive().await;
        let lead = stage.aether_agent.as_ref().unwrap();
        let (reviewer, refusal) = admit_reviewer(&h, &stage, lead, REVIEW_MODEL).await;
        assert_eq!(refusal, None);
        let base = git(&workspace, &["rev-parse", "HEAD"]);
        let committed = change(&workspace);
        let verdict = json!({
            "verdict": word,
            "head": committed["commit"],
            "base": base,
            "risk": "medium",
            "resolved_findings": [],
            "findings": [
                {"file": "src/input.rs", "line": 9, "summary": "Drops the last input",
                 "severity": "blocker", "citation": "Process every input"},
                {"path": "src/output.rs", "line": 7, "description": "Output is empty",
                 "blocking": true, "probe": {"command": "check-output", "expected": "full", "observed": "empty"}},
                {"area": "UI", "line": 2, "evidence": "Spacing could improve", "blocking": false}
            ]
        });
        let message = format!("REVIEW VERDICT: {verdict}");
        executor::reviewer_message(&h.ctx, lead, &reviewer, 1, &message)
            .await
            .unwrap();
        let reviewer_notes = notes_for(&h, &reviewer);
        assert!(
            !reviewer_notes
                .iter()
                .any(|note| note.contains("Restate your verdict")),
            "{word}: {reviewer_notes:?}"
        );
        let lead_notes = notes_for(&h, lead).join("\n");
        assert!(
            lead_notes.contains("Drops the last input at src/input.rs:9"),
            "{lead_notes}"
        );
        assert!(
            lead_notes.contains("Output is empty at src/output.rs:7"),
            "{lead_notes}"
        );
        assert!(
            !lead_notes.contains("Spacing could improve"),
            "{lead_notes}"
        );
    }
}
