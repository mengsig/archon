//! An adaptive reviewer's verdict is read from the end of its final message
//! in the forms reviewers write, a live reviewer with an unreadable one is
//! asked once, and a replacement's readable verdict counts.

use archon_core::aether_ids::AetherAgentId;
use archon_core::protocol::Reply;
use archon_core::run::{StageOutcome, StageRun};
use serde_json::{Value, json};

use super::only_running;
use super::records::{precheck, record, refusal};
use crate::common::delivery::{blocker, pass_by, shipped_by};
use crate::common::{Harness, REVIEW_MODEL, git};
use crate::executor::adaptive_item;

const SUMMARY: &str = "Built and reviewed.";

/// A reviewer's final message and record, given the head it reviewed.
type Form = fn(&Value) -> (String, Option<Value>);

/// An adaptive lead with one delegated reviewer and the change it proposes.
async fn reviewed(h: &Harness) -> (StageRun, AetherAgentId, StageOutcome) {
    adaptive_item(h).await;
    let lead = only_running(h, "build").await;
    let parent = lead.aether_agent.clone().expect("a running lead");
    let reviewer = h.backend.delegate(&parent, REVIEW_MODEL);
    let named = pass_by(std::slice::from_ref(&reviewer));
    let built = shipped_by(h, &lead, SUMMARY, named).await;
    (lead, reviewer, built)
}

fn head_of(built: &StageOutcome) -> Value {
    record(built.clone())["commit"].clone()
}

fn fresh_notes(h: &Harness) -> usize {
    let notes = h.backend.notes();
    let fresh = |text: &str| text.contains("fresh reviewer") || text.contains("INFRASTRUCTURE");
    notes.iter().filter(|(_, text)| fresh(text)).count()
}

#[tokio::test]
async fn every_canonical_ending_counts_as_the_reviewer_s_verdict() {
    let forms: [(&str, Form); 6] = [
        ("VERDICT: PASS", |head| {
            let record = json!({"head": head, "findings": []});
            ("Checked the diff.\nVERDICT: PASS".into(), Some(record))
        }),
        ("**VERDICT: FAIL**", |head| {
            let record = json!({"head": head, "findings": [blocker("lost write")]});
            (
                "One blocker: a retry loses writes.\n\n**VERDICT: FAIL**".into(),
                Some(record),
            )
        }),
        ("Review verdict: **fail**", |head| {
            let record = json!({"head": head, "findings": [blocker("lost write")]});
            ("Review verdict: **fail**  \n".into(), Some(record))
        }),
        ("bare JSON pass", |head| {
            let json = json!({"verdict": "pass", "head": head, "risk": "low", "findings": []});
            (json.to_string(), None)
        }),
        ("fenced JSON fail", |head| {
            let json =
                json!({"verdict": "fail", "head": head, "findings": [blocker("lost write")]});
            let pretty = serde_json::to_string_pretty(&json).unwrap();
            let text = format!(
                "Review head: {}\nReview verdict: **fail**\n```json\n{pretty}\n```",
                head.as_str().unwrap()
            );
            (text, None)
        }),
        ("structured record with prose", |head| {
            let record = json!({"verdict": "pass", "head": head, "findings": []});
            (
                "Reviewed every changed file; no blockers.".into(),
                Some(record),
            )
        }),
    ];
    for (form, message) in forms {
        let h = Harness::new().await;
        let (lead, reviewer, built) = reviewed(&h).await;
        let (summary, structured) = message(&head_of(&built));
        let pass = !summary.to_ascii_lowercase().contains("fail");
        h.backend.complete_delegated_with(
            &reviewer,
            StageOutcome::Completed {
                summary,
                structured,
            },
        );
        let reply = precheck(&h, &lead, record(built)).await;
        match pass {
            true => assert!(matches!(reply, Ok(Reply::Ok)), "{form}: {reply:?}"),
            false => {
                let why = refusal(reply);
                assert!(!why.contains("fresh reviewer"), "{form}: {why}");
            }
        }
        assert_eq!(fresh_notes(&h), 0, "{form} needs no replacement");
    }
}

#[tokio::test]
async fn a_verdict_tied_to_another_head_or_contradicting_its_record_is_not_counted() {
    for case in ["wrong head", "disagreement"] {
        let h = Harness::new().await;
        let (lead, reviewer, built) = reviewed(&h).await;
        let main = git(&h.repo, &["rev-parse", "main"]);
        let (summary, structured) = match case {
            "wrong head" => (
                json!({"verdict": "pass", "head": main, "findings": []}).to_string(),
                None,
            ),
            _ => (
                "**VERDICT: PASS**".to_owned(),
                Some(
                    json!({"verdict": "fail", "head": head_of(&built), "findings": [blocker("lost write")]}),
                ),
            ),
        };
        h.backend.complete_delegated_with(
            &reviewer,
            StageOutcome::Completed {
                summary,
                structured,
            },
        );
        let why = refusal(precheck(&h, &lead, record(built)).await);
        assert!(!why.contains("INFRASTRUCTURE"), "{case}: {why}");
        assert!(why.contains("review"), "{case}: {why}");
    }
}

#[tokio::test]
async fn a_live_reviewer_asked_once_counts_its_restated_verdict() {
    let h = Harness::new().await;
    let (lead, reviewer, built) = reviewed(&h).await;
    let parent = lead.aether_agent.clone().unwrap();
    let head = head_of(&built);
    let unreadable = StageOutcome::Completed {
        summary: "VERDICT: PASS\nPending CI, though.".into(),
        structured: Some(json!({"head": head, "findings": []})),
    };
    h.backend.settle_delegated_task_with(&reviewer, unreadable);
    archon_daemon::executor::reviewer_settled(&h.ctx, &parent, &reviewer)
        .await
        .unwrap();
    let asked = h.backend.notes();
    let asked = asked
        .iter()
        .filter(|(to, text)| to == &reviewer && text.contains("Restate"));
    assert_eq!(asked.count(), 1, "the same reviewer is asked once");
    let restated = StageOutcome::Completed {
        summary: "Restated.\n`VERDICT: PASS`".into(),
        structured: Some(json!({"head": head, "findings": []})),
    };
    h.backend.complete_delegated_with(&reviewer, restated);
    let reply = precheck(&h, &lead, record(built)).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
    assert_eq!(fresh_notes(&h), 0, "no replacement once it restated");
}

#[tokio::test]
async fn a_replacement_s_whole_change_verdict_counts() {
    let h = Harness::new().await;
    let (lead, original, built) = reviewed(&h).await;
    let parent = lead.aether_agent.clone().unwrap();
    h.backend
        .complete_delegated_with(&original, crate::common::completed("Done."));
    archon_daemon::executor::reviewer_settled(&h.ctx, &parent, &original)
        .await
        .unwrap();
    assert_eq!(fresh_notes(&h), 1, "one replacement is asked for");
    let fresh = h.backend.delegate(&parent, REVIEW_MODEL);
    let base = git(&h.repo, &["rev-parse", "main"]);
    let whole = json!({"verdict": "pass", "head": head_of(&built), "base": base, "findings": []});
    h.backend.complete_delegated_with(
        &fresh,
        StageOutcome::Completed {
            summary: format!("Whole change read.\n{whole}"),
            structured: None,
        },
    );
    let mut proposed = record(built);
    proposed["review"] = pass_by(std::slice::from_ref(&fresh))["review"].clone();
    let reply = precheck(&h, &lead, proposed).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
    let stop = h.backend.notes();
    assert!(!stop.iter().any(|(_, text)| text.contains("INFRASTRUCTURE")));
}

#[tokio::test]
async fn a_recorded_pass_cannot_override_a_trailing_fail_or_hedged_pass_followed_by_prose() {
    for summary in [
        "VERDICT: FAIL\nOne blocker: the retry drops pending writes.",
        "VERDICT: PASS\nPending CI, though.",
        "```json\n{\"verdict\":\"fail\",\"findings\":[]}\n```\nFix the retry bug before shipping.",
        "Final verdict is FAIL.",
        "The verdict is FAIL.",
        "The verdict is a failure.",
        "The verdict is that this change fails review.",
    ] {
        let h = Harness::new().await;
        let (lead, reviewer, built) = reviewed(&h).await;
        let head = head_of(&built);
        h.backend.complete_delegated_with(
            &reviewer,
            StageOutcome::Completed {
                summary: summary.into(),
                structured: Some(json!({"verdict": "pass", "head": head, "findings": []})),
            },
        );
        let why = refusal(precheck(&h, &lead, record(built)).await);
        assert!(why.contains("review"), "{summary:?}: {why}");
    }
}

#[tokio::test]
async fn wrap_up_prose_mentioning_verdict_keeps_recorded_fail_blocking_and_replacement_counted() {
    for wrap_up in [
        "Submitted the review verdict.",
        "Submitted the review verdict after the tests passed.",
    ] {
        let h = Harness::new().await;
        let (lead, reviewer, built) = reviewed(&h).await;
        let head = head_of(&built);
        h.backend.complete_delegated_with(
            &reviewer,
            StageOutcome::Completed {
                summary: wrap_up.into(),
                structured: Some(json!({
                    "verdict": "fail",
                    "head": head,
                    "findings": [blocker("lost write")],
                })),
            },
        );
        let why = refusal(precheck(&h, &lead, record(built)).await);
        assert!(!why.contains("fresh reviewer"), "{wrap_up}: {why}");
        assert_eq!(fresh_notes(&h), 0, "a recorded fail must block directly");
    }

    let h = Harness::new().await;
    let (lead, original, built) = reviewed(&h).await;
    let parent = lead.aether_agent.clone().unwrap();
    let head = head_of(&built);
    h.backend
        .complete_delegated_with(&original, crate::common::completed("Done."));
    archon_daemon::executor::reviewer_settled(&h.ctx, &parent, &original)
        .await
        .unwrap();
    let fresh = h.backend.delegate(&parent, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &fresh,
        StageOutcome::Completed {
            summary: "Submitted the review verdict.".into(),
            structured: Some(json!({"verdict": "pass", "head": head, "findings": []})),
        },
    );
    let mut proposed = record(built);
    proposed["review"] = pass_by(std::slice::from_ref(&fresh))["review"].clone();
    let reply = precheck(&h, &lead, proposed).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
    let stop = h.backend.notes();
    assert!(!stop.iter().any(|(_, text)| text.contains("INFRASTRUCTURE")));
}

#[tokio::test]
async fn a_whole_change_replacement_counts_without_base() {
    let h = Harness::new().await;
    let (lead, original, built) = reviewed(&h).await;
    let parent = lead.aether_agent.clone().unwrap();
    let base = git(&h.repo, &["rev-parse", "main"]);
    let head = head_of(&built);
    h.backend.complete_delegated_with(
        &original,
        StageOutcome::Completed {
            summary: "Done.".into(),
            structured: Some(json!({"head": head, "base": base})),
        },
    );
    archon_daemon::executor::reviewer_settled(&h.ctx, &parent, &original)
        .await
        .unwrap();
    assert_eq!(fresh_notes(&h), 1, "one replacement is asked for");
    let fresh = h.backend.delegate(&parent, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &fresh,
        StageOutcome::Completed {
            summary: "VERDICT: PASS".into(),
            structured: Some(json!({"verdict": "pass", "head": head, "findings": []})),
        },
    );
    let mut proposed = record(built);
    proposed["review"] = pass_by(std::slice::from_ref(&fresh))["review"].clone();
    let reply = precheck(&h, &lead, proposed).await;
    assert!(matches!(reply, Ok(Reply::Ok)), "{reply:?}");
    let stop = h.backend.notes();
    assert!(!stop.iter().any(|(_, text)| text.contains("INFRASTRUCTURE")));
}

#[tokio::test]
async fn a_delta_cannot_fill_a_whole_change_replacement_slot() {
    let h = Harness::new().await;
    let (lead, first_reviewer, first_built) = reviewed(&h).await;
    let parent = lead.aether_agent.clone().unwrap();
    let first = head_of(&first_built);
    h.backend.complete_delegated_with(
        &first_reviewer,
        StageOutcome::Completed {
            summary: "VERDICT: PASS".into(),
            structured: Some(json!({"verdict": "pass", "head": first, "findings": []})),
        },
    );
    let original = h.backend.delegate(&parent, REVIEW_MODEL);
    let second_built =
        shipped_by(&h, &lead, SUMMARY, pass_by(std::slice::from_ref(&original))).await;
    let second = head_of(&second_built);
    h.backend
        .complete_delegated_with(&original, crate::common::completed("Done."));
    archon_daemon::executor::reviewer_settled(&h.ctx, &parent, &original)
        .await
        .unwrap();
    let delta = h.backend.delegate(&parent, REVIEW_MODEL);
    h.backend.complete_delegated_with(
        &delta,
        StageOutcome::Completed {
            summary: "VERDICT: PASS".into(),
            structured: Some(json!({
                "verdict": "pass",
                "head": second,
                "base": first,
                "findings": [],
            })),
        },
    );
    let mut proposed = record(second_built);
    proposed["review"] = pass_by(&[first_reviewer, delta])["review"].clone();
    let why = refusal(precheck(&h, &lead, proposed).await);
    assert!(
        why.contains("review") && !why.contains("read only from"),
        "a delta must not satisfy a whole-change replacement slot: {why}"
    );
}
