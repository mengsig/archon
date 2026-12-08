use archon_pipeline::review::roles::RoleVerdict;

use super::*;

const CHECK: RoleResultCheck = RoleVerdict::readable_head;

#[test]
fn a_reviewed_range_is_never_replaced_by_the_assigned_range() {
    let review = StageOutcome::Completed {
        summary: "VERDICT: PASS".into(),
        structured: Some(json!({"head":"aaaaaaa","base":"bbbbbbb","assigned_range":"legacy"})),
    };
    let assigned = "Review head: ccccccc\nReview base: ddddddd";
    let StageOutcome::Completed {
        structured: Some(data),
        ..
    } = with_assignment(review, assigned)
    else {
        panic!("completed review")
    };
    assert_eq!(data["head"], "aaaaaaa");
    assert_eq!(data["base"], "bbbbbbb");
    assert_eq!(
        data["assigned_range"],
        json!({"head":"ccccccc","base":"ddddddd"})
    );
}

#[test]
fn only_the_objective_can_supply_an_assignment() {
    let review = StageOutcome::Completed {
        summary: "VERDICT: PASS".into(),
        structured: Some(json!({"assigned_range":{"head":"aaaaaaa"}, "findings":[]})),
    };
    let StageOutcome::Completed {
        summary,
        structured,
    } = with_assignment(review, "")
    else {
        panic!("expected completed review")
    };
    assert_eq!(summary, "VERDICT: PASS");
    assert_eq!(structured, Some(json!({"findings":[]})));
}

#[test]
fn later_text_wins_and_the_task_wins_unproven_order() {
    let result = StageOutcome::Completed {
        summary: "VERDICT: FAIL".into(),
        structured: Some(json!({"head":"1234567", "findings":[{"blocking":true}]})),
    };
    let message = json!({"seq":42, "at":"2026-01-02T12:00:00Z", "kind":{"content":[{"type":"text","text":"VERDICT: PASS"}]}});
    for order in [None, Some(42), Some(43)] {
        assert_eq!(
            select(Some(result.clone()), order, &message, CHECK).unwrap(),
            result
        );
    }
    let earlier = Some(41);
    let latest = select(Some(result.clone()), earlier, &message, CHECK).unwrap();
    assert!(
        matches!(latest, StageOutcome::Completed {summary, structured:Some(data)} if summary == "VERDICT: PASS" && data.get("findings").is_none() && data["head"] == "1234567")
    );
    assert!(
        matches!(select(None, None, &message, CHECK).unwrap(), StageOutcome::Completed {summary, ..} if summary == "VERDICT: PASS")
    );
    let missing_time = json!({"seq":42, "kind": message["kind"]});
    assert_eq!(
        select(Some(result.clone()), earlier, &missing_time, CHECK).unwrap(),
        result
    );
}

#[test]
fn assistant_text_blocks_preserve_existing_line_boundaries() {
    for (parts, expected) in [
        (["VERDICT: PASS", " if fixed"], "VERDICT: PASS if fixed"),
        (["VERDICT: ", "PASS"], "VERDICT: PASS"),
    ] {
        let message = json!({"kind":{"content":[
            {"type":"text","text":parts[0]},
            {"type":"text","text":parts[1]}
        ]}});
        assert_eq!(
            select(None, None, &message, CHECK).unwrap(),
            StageOutcome::Completed {
                summary: expected.into(),
                structured: None
            }
        );
    }
}

#[test]
fn role_assignment_and_warm_role_verdicts_are_extracted() {
    let review = StageOutcome::Completed {
        summary: "VERDICT: BLOCKED".into(),
        structured: Some(json!({"head": "aaaaaaa", "findings": []})),
    };
    let objective = "Review role: tester\nReview head: ccccccc\nReview base: ddddddd";
    let StageOutcome::Completed {
        structured: Some(data),
        ..
    } = with_assignment(review, objective)
    else {
        panic!("expected completed review")
    };
    assert_eq!(data["assigned_role"], "tester");
    assert_eq!(data["role"], "tester");

    let blocked = StageOutcome::Completed {
        summary: "VERDICT: BLOCKED".into(),
        structured: Some(
            json!({"role": "code_reviewer", "head": "1234567", "findings": blocker()}),
        ),
    };
    let result = json!({"role":"code_reviewer", "outcome":"ACCEPTED", "base":"1234567",
        "head":"7654321", "findings":[], "resolved_findings":[{"id":"CR-1","resolved":true}]});
    let text = format!("Review result: {result}\nVERDICT: ACCEPTED");
    let warm = json!({"seq":50, "at":"2026-01-02T12:00:00Z", "kind":{"content":[{"type":"text","text":text}]}});
    let latest = select(Some(blocked.clone()), Some(41), &warm, CHECK).unwrap();
    let StageOutcome::Completed {
        structured: Some(data),
        ..
    } = latest
    else {
        panic!("warm review")
    };
    assert_eq!(data["head"], "7654321");
    assert_eq!(data["base"], "1234567");
    assert_eq!(data["resolved_findings"], result["resolved_findings"]);
    let mut stale = warm;
    stale["kind"]["content"][0]["text"] = "VERDICT: ACCEPTED".into();
    assert_eq!(
        select(Some(blocked.clone()), Some(41), &stale, CHECK).unwrap(),
        blocked
    );
}

fn recorded(verdict: &str, findings: Value) -> StageOutcome {
    StageOutcome::Completed {
        summary: format!("Read the change.\nVERDICT: {verdict}"),
        structured: Some(
            json!({"role": "code_reviewer", "assigned_role": "code_reviewer",
            "outcome": verdict, "head": "1234567", "findings": findings}),
        ),
    }
}

fn later(text: &str) -> Value {
    json!({"seq":50, "at":"2026-01-02T12:00:00Z", "kind":{"content":[{"type":"text","text":text}]}})
}

#[test]
fn chat_after_a_blocked_role_verdict_keeps_the_verdict_and_its_findings() {
    let blocked = recorded(
        "BLOCKED",
        json!([{"id": "CR-1", "blocking": true, "summary": "empty input panics"}]),
    );
    for text in [
        "Happy to look again once the fix lands.",
        "To summarise the findings above:\nVERDICT: BLOCKED",
    ] {
        assert_eq!(
            select(Some(blocked.clone()), Some(41), &later(text), CHECK).unwrap(),
            blocked,
            "{text}"
        );
    }
}

#[test]
fn chat_after_an_accepted_role_verdict_keeps_the_accept() {
    let accepted = recorded("ACCEPTED", json!([]));
    let chat = later("Anything else you need from me?");
    assert_eq!(
        select(Some(accepted.clone()), Some(41), &chat, CHECK).unwrap(),
        accepted
    );
}

#[test]
fn a_blocked_verdict_without_a_verdict_line_survives_a_restatement() {
    let mut blocked = recorded("BLOCKED", blocker());
    let StageOutcome::Completed { summary, .. } = &mut blocked else {
        unreachable!("a role review is completed")
    };
    *summary = "Empty input panics; see CR-1.".into();
    let restated = later("As I said, CR-1 stands.\nVERDICT: BLOCKED");
    assert_eq!(
        select(Some(blocked.clone()), Some(41), &restated, CHECK).unwrap(),
        blocked
    );
}

#[test]
fn a_later_verdict_without_a_valid_result_line_never_replaces_the_verdict() {
    let accepted = recorded("ACCEPTED", json!([]));
    let blocked = recorded("BLOCKED", blocker());
    let result = |head: &str, outcome: &str| {
        json!({"role":"code_reviewer", "outcome":outcome, "base":"1234567", "head":head,
            "findings":[]})
    };
    for (earlier, text) in [
        (
            &accepted,
            "Thinking again, this is risky.\nVERDICT: BLOCKED".to_owned(),
        ),
        (
            &accepted,
            "All good, as above. Nothing else.\nVERDICT: ACCEPTED".to_owned(),
        ),
        (&blocked, "CR-1 is fixed now.\nVERDICT: ACCEPTED".to_owned()),
        (
            &blocked,
            format!(
                "Review result: {}\n\nVERDICT: ACCEPTED",
                result("7654321", "ACCEPTED")
            ),
        ),
        (
            &blocked,
            format!(
                "Review result: {}\nVERDICT: ACCEPTED",
                result("7654321", "BLOCKED")
            ),
        ),
        (
            &blocked,
            format!(
                "Review result: {}\nVERDICT: ACCEPTED",
                result("1234567abc", "ACCEPTED")
            ),
        ),
        (
            &blocked,
            "Review result: {not json\nVERDICT: ACCEPTED".to_owned(),
        ),
    ] {
        assert_eq!(
            select(Some(earlier.clone()), Some(41), &later(&text), CHECK).unwrap(),
            *earlier,
            "{text}"
        );
    }
}

#[test]
fn an_unreadable_later_message_keeps_the_verdict() {
    let blocked = recorded("BLOCKED", blocker());
    let mut unreadable = later("");
    unreadable["kind"]["content"] = json!([{"type": "text", "text": 7}]);
    assert_eq!(
        select(Some(blocked.clone()), Some(41), &unreadable, CHECK).unwrap(),
        blocked
    );
    unreadable["kind"] = json!({"role": "assistant"});
    assert_eq!(
        select(Some(blocked.clone()), Some(41), &unreadable, CHECK).unwrap(),
        blocked
    );
}

fn blocker() -> Value {
    json!([{"id": "CR-1", "blocking": true, "summary": "empty input panics"}])
}

fn recorded_at(head: &str, verdict: &str, findings: Value) -> StageOutcome {
    let mut review = recorded(verdict, findings);
    if let StageOutcome::Completed {
        structured: Some(data),
        ..
    } = &mut review
    {
        data["head"] = head.into();
    }
    review
}

/// A warm re-check result for `head`, with `extra` keys over a readable result.
fn result_text(outcome: &str, head: &str, extra: Value) -> String {
    let mut data = json!({"role": "code_reviewer", "outcome": outcome, "base": "0000000",
        "head": head, "findings": []});
    if outcome == "BLOCKED" {
        data["findings"] = json!([{"id": "CR-2", "blocking": true, "summary": "still panics"}]);
    }
    for (key, value) in extra.as_object().expect("extra keys") {
        data[key] = value.clone();
    }
    format!("Review result: {data}\nVERDICT: {outcome}")
}

fn head_and_verdict(outcome: StageOutcome) -> (String, String) {
    let StageOutcome::Completed {
        summary,
        structured: Some(data),
    } = outcome
    else {
        panic!("expected a role verdict")
    };
    let verdict = summary.lines().next_back().unwrap_or_default().to_owned();
    (
        data["head"].as_str().unwrap_or_default().to_owned(),
        verdict,
    )
}

#[test]
fn results_the_daemon_would_reject_never_replace_a_readable_blocker() {
    let blocked = recorded("BLOCKED", blocker());
    for text in [
        result_text("MAYBE", "7654321", json!({})),
        result_text("BLOCKED", "7654321", json!({"findings": []})),
        result_text("ACCEPTED", "7654321", json!({"findings": [{"id": "CR-2"}]})),
        result_text("ACCEPTED", "not-a-commit", json!({})),
        result_text("ACCEPTED", "76543", json!({})),
        result_text("ACCEPTED", "7654321", json!({"base": "zzzzzzz"})),
        result_text("ACCEPTED", "7654321", json!({"base": "7654321ab"})),
        result_text("ACCEPTED", "7654321", json!({"role": "tester"})),
    ] {
        assert_eq!(
            select(Some(blocked.clone()), Some(41), &later(&text), CHECK).unwrap(),
            blocked,
            "{text}"
        );
    }
}

#[test]
fn a_head_in_another_case_is_the_same_head() {
    for (recorded_head, spellings) in [
        ("abcdef1", ["ABCDEF1", "ABCDEF1234", "AbCdEf1..."]),
        ("ABCDEF1", ["abcdef1", "abcdef1234", "ABCDEF1"]),
    ] {
        let blocked = recorded_at(recorded_head, "BLOCKED", blocker());
        for head in spellings {
            let text = result_text("ACCEPTED", head, json!({}));
            assert_eq!(
                select(Some(blocked.clone()), Some(41), &later(&text), CHECK).unwrap(),
                blocked,
                "{recorded_head} then {head}"
            );
        }
        let text = result_text("ACCEPTED", "ABCDEF2", json!({}));
        let replaced = select(Some(blocked), Some(41), &later(&text), CHECK).unwrap();
        assert_eq!(
            head_and_verdict(replaced),
            ("ABCDEF2".into(), "VERDICT: ACCEPTED".into())
        );
    }
}

#[test]
fn a_valid_result_on_the_same_head_repairs_an_unreadable_verdict() {
    let mut missing_findings = recorded("BLOCKED", json!([]));
    if let StageOutcome::Completed {
        structured: Some(data),
        ..
    } = &mut missing_findings
    {
        data.as_object_mut().unwrap().remove("findings");
    }
    for unreadable in [recorded("BLOCKED", json!([])), missing_findings] {
        assert!(
            role_review(&unreadable, CHECK)
                .unwrap()
                .readable_head
                .is_none()
        );
        let text = result_text("ACCEPTED", "1234567", json!({}));
        let repaired = select(Some(unreadable), Some(41), &later(&text), CHECK).unwrap();
        assert_eq!(
            head_and_verdict(repaired),
            ("1234567".into(), "VERDICT: ACCEPTED".into())
        );
    }
}

#[test]
fn a_blocked_result_on_a_new_head_replaces_an_accept() {
    let accepted = recorded("ACCEPTED", json!([]));
    let text = result_text("BLOCKED", "7654321", json!({}));
    let replaced = select(Some(accepted), Some(41), &later(&text), CHECK).unwrap();
    let StageOutcome::Completed {
        structured: Some(data),
        ..
    } = &replaced
    else {
        panic!("expected a role verdict")
    };
    assert_eq!(data["findings"][0]["id"], "CR-2");
    assert_eq!(
        head_and_verdict(replaced),
        ("7654321".into(), "VERDICT: BLOCKED".into())
    );
}

#[test]
fn a_result_for_another_role_is_ignored() {
    let accepted = recorded("ACCEPTED", json!([]));
    let text = result_text("BLOCKED", "7654321", json!({"role": "tester"}));
    assert_eq!(
        select(Some(accepted.clone()), Some(41), &later(&text), CHECK).unwrap(),
        accepted
    );
}

#[test]
fn a_result_line_that_fails_to_parse_is_reported_and_the_verdict_kept() {
    let blocked = recorded("BLOCKED", blocker());
    let reviewed = role_review(&blocked, CHECK).expect("a role review");
    for text in [
        "Review result: {not json\nVERDICT: ACCEPTED".to_owned(),
        result_text("BLOCKED", "7654321", json!({"findings": []})),
    ] {
        let message = later(&text);
        let read = recheck(&message, &reviewed, CHECK);
        assert!(matches!(read, Recheck::Unparsed(_)), "{text}: {read:?}");
        assert_eq!(
            select(Some(blocked.clone()), Some(41), &message, CHECK).unwrap(),
            blocked
        );
    }
    let chat = later("CR-1 is fixed.\nVERDICT: ACCEPTED");
    let read = recheck(&chat, &reviewed, CHECK);
    assert!(
        matches!(read, Recheck::Stands),
        "chat is no result line: {read:?}"
    );
}

#[test]
fn an_assignment_written_as_markdown_still_names_its_role_and_range() {
    let objective = "Verify the change.\n- **Review role:** `qa`\n* Review head: `abcdef1`\n> Review base: 1234567\n";
    assert_eq!(
        assignment(objective),
        json!({"role": "qa", "head": "abcdef1", "base": "1234567"})
    );
    let review = StageOutcome::Completed {
        summary: "Matches the brief.\nVERDICT: ACCEPTED".into(),
        structured: Some(json!({"outcome": "ACCEPTED", "findings": []})),
    };
    let StageOutcome::Completed {
        summary,
        structured,
    } = with_assignment(review, objective)
    else {
        panic!("completed review")
    };
    let read = RoleVerdict::parse("agt_qa", &summary, structured.as_ref()).unwrap();
    assert_eq!(read.role.as_str(), "qa");
    assert_eq!(
        (read.head.as_str(), read.base.as_deref()),
        ("abcdef1", Some("1234567"))
    );
}
