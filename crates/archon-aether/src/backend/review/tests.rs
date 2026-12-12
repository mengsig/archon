use archon_core::ports::{RoleRead, RoleUnread};
use archon_pipeline::review::assignment_lines;
use archon_pipeline::review::roles::{RoleVerdict, VerificationRole};
use async_trait::async_trait;

use super::*;

/// Full commit ids, each the parent of the next.
const HISTORY: [&str; 6] = [
    "0000000000000000000000000000000000000000",
    "1234567fffffffffffffffffffffffffffffffff",
    "7654321ab0000000000000000000000000000000",
    "abcdef1234000000000000000000000000000000",
    "abcdef2000000000000000000000000000000000",
    "abcdef3000000000000000000000000000000000",
];

/// Reads role results as the daemon does over the linear [`HISTORY`].
struct Linear;

impl Linear {
    fn resolve(raw: &str) -> Option<usize> {
        let raw = raw.to_ascii_lowercase();
        let mut matches = HISTORY
            .iter()
            .enumerate()
            .filter(|(_, id)| id.starts_with(&raw));
        let found = matches.next().map(|(at, _)| at);
        matches.next().is_none().then_some(found).flatten()
    }
}

#[async_trait]
impl RoleResultReader for Linear {
    async fn read(
        &self,
        summary: &str,
        structured: Option<&Value>,
    ) -> Result<Result<RoleRead, RoleUnread>, ArchonError> {
        let role = VerificationRole::of_result(structured);
        let unread = |why: String| {
            let role = role.map(|role| role.as_str().to_owned());
            Ok(Err(RoleUnread { role, why }))
        };
        let verdict = match RoleVerdict::parse("agt_role", summary, structured) {
            Ok(verdict) => verdict,
            Err(why) => return unread(why),
        };
        if let Some(why) = verdict.coverage_error {
            return unread(why);
        }
        let Some(head) = Self::resolve(&verdict.head) else {
            return unread(format!("head {} does not resolve", verdict.head));
        };
        let base = verdict.base.as_deref().map(Self::resolve);
        if base.is_some_and(|base| base.is_none_or(|base| base >= head)) {
            return unread("the base is not an ancestor of the head".into());
        }
        Ok(Ok(RoleRead {
            role: verdict.role.as_str().to_owned(),
            head: HISTORY[head].into(),
            base: base.flatten().map(|base| HISTORY[base].to_owned()),
        }))
    }
}

/// The role walk over `messages`, newest first, all after the task result.
async fn walk(completed: &StageOutcome, messages: &[Value]) -> StageOutcome {
    let reviewed = role_review(completed, &Linear, "").await.unwrap();
    let oldest_first: Vec<_> = messages.iter().rev().cloned().collect();
    match chain(reviewed, &oldest_first, &Linear).await.unwrap() {
        Some((summary, data)) => StageOutcome::Completed {
            summary,
            structured: Some(data),
        },
        None => completed.clone(),
    }
}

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
            select(Some(result.clone()), order, &message).unwrap(),
            result
        );
    }
    let earlier = Some(41);
    let latest = select(Some(result.clone()), earlier, &message).unwrap();
    assert!(
        matches!(latest, StageOutcome::Completed {summary, structured:Some(data)} if summary == "VERDICT: PASS" && data.get("findings").is_none() && data["head"] == "1234567")
    );
    assert!(
        matches!(select(None, None, &message).unwrap(), StageOutcome::Completed {summary, ..} if summary == "VERDICT: PASS")
    );
    let missing_time = json!({"seq":42, "kind": message["kind"]});
    assert_eq!(
        select(Some(result.clone()), earlier, &missing_time).unwrap(),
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
            select(None, None, &message).unwrap(),
            StageOutcome::Completed {
                summary: expected.into(),
                structured: None
            }
        );
    }
}

#[test]
fn an_objective_role_is_assigned_to_the_review() {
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
    assert!(
        data["role"].is_null(),
        "the reviewer's own labels stay its own"
    );
    let role = VerificationRole::of_result(Some(&data));
    assert_eq!(role, Some(VerificationRole::Tester));
}

#[test]
fn an_objective_cannot_turn_a_nested_qa_acceptance_into_code_review() {
    let review = StageOutcome::Completed {
        summary: "Matches the brief.\nVERDICT: ACCEPTED".into(),
        structured: Some(json!({"review": {"role": "qa"}, "outcome": "ACCEPTED",
            "head": "1234567", "findings": []})),
    };
    let StageOutcome::Completed {
        summary,
        structured,
    } = with_assignment(review, "Review role: code_reviewer")
    else {
        panic!("completed review")
    };
    let read = RoleVerdict::parse("agt_qa", &summary, structured.as_ref());
    assert!(read.is_err(), "conflicting roles are unreadable: {read:?}");
    assert_eq!(
        VerificationRole::of_result(structured.as_ref()),
        Some(VerificationRole::CodeReviewer),
        "a conflict binds later results to the assigned role"
    );
}

#[tokio::test]
async fn a_corrected_result_matching_the_assignment_repairs_a_mislabelled_record() {
    let mislabelled = edited(recorded("BLOCKED", blocker()), |data| {
        data["role"] = "tester".into();
        data["assigned_role"] = "qa".into();
    });
    let reviewed = role_review(&mislabelled, &Linear, "").await.unwrap();
    assert!(reviewed.anchors.is_empty(), "a role conflict is unreadable");
    assert_eq!(reviewed.role.as_deref(), Some("qa"));
    let as_tester = result_text("ACCEPTED", "7654321", json!({"role": "tester"}));
    assert_eq!(walk(&mislabelled, &[later(&as_tester)]).await, mislabelled);
    let as_qa = result_text("ACCEPTED", "7654321", json!({"role": "qa"}));
    let read = head_and_verdict(walk(&mislabelled, &[later(&as_qa)]).await);
    assert_eq!(read, ("7654321".into(), "VERDICT: ACCEPTED".into()));
}

#[tokio::test]
async fn a_warm_result_on_a_new_head_carries_its_own_range_and_resolutions() {
    let blocked = recorded("BLOCKED", blocker());
    let resolved = json!([{"id": "CR-1", "status": "resolved"}]);
    let text = result_text(
        "ACCEPTED",
        "7654321",
        json!({"base": "1234567",
        "resolved_findings": resolved}),
    );
    let StageOutcome::Completed {
        structured: Some(data),
        ..
    } = walk(&blocked, &[later(&text)]).await
    else {
        panic!("warm review")
    };
    assert_eq!(
        (data["head"].as_str(), data["base"].as_str()),
        (Some("7654321"), Some("1234567"))
    );
    assert_eq!(data["resolved_findings"], resolved);
    assert_eq!(data["assigned_role"], "code_reviewer");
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

fn blocker() -> Value {
    json!([{"id": "CR-1", "blocking": true, "summary": "empty input panics"}])
}

/// `review` with its structured data edited by `edit`.
fn edited(mut review: StageOutcome, edit: impl FnOnce(&mut Value)) -> StageOutcome {
    let StageOutcome::Completed {
        structured: Some(data),
        ..
    } = &mut review
    else {
        unreachable!("a role review is completed with data")
    };
    edit(data);
    review
}

/// A warm re-check result for `head` from the recorded head 1234567, with `extra` keys
/// over a readable result.
fn result_text(outcome: &str, head: &str, extra: Value) -> String {
    let mut data = json!({"role": "code_reviewer", "outcome": outcome, "base": "1234567",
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

#[tokio::test]
async fn chat_and_restatements_keep_a_role_verdict_and_its_findings() {
    let blocked = recorded("BLOCKED", blocker());
    let mut no_verdict_line = blocked.clone();
    if let StageOutcome::Completed { summary, .. } = &mut no_verdict_line {
        *summary = "Empty input panics; see CR-1.".into();
    }
    let accepted = recorded("ACCEPTED", json!([]));
    for (earlier, text) in [
        (&blocked, "Happy to look again once the fix lands."),
        (
            &blocked,
            "To summarise the findings above:\nVERDICT: BLOCKED",
        ),
        (&blocked, "CR-1 is fixed now.\nVERDICT: ACCEPTED"),
        (
            &no_verdict_line,
            "As I said, CR-1 stands.\nVERDICT: BLOCKED",
        ),
        (&accepted, "Anything else you need from me?"),
        (
            &accepted,
            "Thinking again, this is risky.\nVERDICT: BLOCKED",
        ),
    ] {
        assert_eq!(walk(earlier, &[later(text)]).await, *earlier, "{text}");
    }
}

#[tokio::test]
async fn an_unreadable_later_message_keeps_the_verdict() {
    let blocked = recorded("BLOCKED", blocker());
    let mut unreadable = later("");
    unreadable["kind"]["content"] = json!([{"type": "text", "text": 7}]);
    assert_eq!(walk(&blocked, &[unreadable.clone()]).await, blocked);
    unreadable["kind"] = json!({"role": "assistant"});
    assert_eq!(walk(&blocked, &[unreadable]).await, blocked);
}

#[tokio::test]
async fn results_the_daemon_would_reject_never_replace_a_readable_blocker() {
    let blocked = recorded("BLOCKED", blocker());
    let accepted = |extra| result_text("ACCEPTED", "7654321", extra);
    for text in [
        result_text("MAYBE", "7654321", json!({})),
        result_text("BLOCKED", "7654321", json!({"findings": []})),
        result_text("ACCEPTED", "7654321", json!({"outcome": "BLOCKED"})),
        accepted(json!({"findings": [{"id": "CR-2"}]})),
        result_text("ACCEPTED", "not-a-commit", json!({})),
        result_text("ACCEPTED", "76543", json!({})),
        result_text("ACCEPTED", "fedcba9", json!({})),
        accepted(json!({"base": "zzzzzzz"})),
        accepted(json!({"base": "7654321ab"})),
        accepted(json!({"base": "abcdef2"})),
        accepted(json!({"role": "tester"})),
        accepted(json!({"base": "0000000"})),
        format!(
            "Review result: {}\nExtra commentary.\nVERDICT: ACCEPTED",
            json!({"role": "code_reviewer",
            "outcome": "ACCEPTED", "base": "1234567", "head": "7654321", "findings": []})
        ),
        "Review result: {not json\nVERDICT: ACCEPTED".to_owned(),
    ] {
        assert_eq!(walk(&blocked, &[later(&text)]).await, blocked, "{text}");
    }
}

#[tokio::test]
async fn a_rejected_result_is_skipped_and_an_older_valid_one_wins() {
    let blocked = recorded("BLOCKED", blocker());
    let newer_invalid = [
        result_text("ACCEPTED", "fedcba9", json!({})),
        result_text("ACCEPTED", "abcdef3", json!({"base": "abcdef3"})),
        result_text("ACCEPTED", "7654321", json!({"base": "abcdef2"})),
        result_text("ACCEPTED", "abcdef3", json!({"role": "qa"})),
    ];
    let valid = later(&result_text("BLOCKED", "abcdef2", json!({})));
    for invalid in newer_invalid {
        let read = walk(&blocked, &[later(&invalid), valid.clone()]).await;
        let read = head_and_verdict(read);
        assert_eq!(
            read,
            ("abcdef2".into(), "VERDICT: BLOCKED".into()),
            "{invalid}"
        );
    }
}

#[tokio::test]
async fn the_newest_of_two_valid_results_wins_when_its_range_is_anchored() {
    let blocked = recorded("BLOCKED", blocker());
    let newest = later(&result_text("ACCEPTED", "abcdef3", json!({})));
    let older = later(&result_text("BLOCKED", "7654321", json!({})));
    let read = head_and_verdict(walk(&blocked, &[newest, older.clone()]).await);
    assert_eq!(read, ("abcdef3".into(), "VERDICT: ACCEPTED".into()));
    let chained = result_text("ACCEPTED", "abcdef3", json!({"base": "7654321"}));
    let read = head_and_verdict(walk(&blocked, &[later(&chained), older.clone()]).await);
    assert_eq!(read, ("abcdef3".into(), "VERDICT: ACCEPTED".into()));
    // A range from a head no message reviewed cannot mask the older blocker.
    let gap = result_text("ACCEPTED", "abcdef3", json!({"base": "abcdef2"}));
    let read = head_and_verdict(walk(&blocked, &[later(&gap), older]).await);
    assert_eq!(read, ("7654321".into(), "VERDICT: BLOCKED".into()));
}

#[tokio::test]
async fn a_head_in_another_case_is_the_same_head() {
    for (recorded_head, spellings) in [
        ("abcdef1", ["ABCDEF1", "ABCDEF1234", "AbCdEf1..."]),
        ("ABCDEF1", ["abcdef1", "abcdef1234", "ABCDEF1"]),
    ] {
        let blocked = edited(recorded("BLOCKED", blocker()), |data| {
            data["head"] = recorded_head.into();
        });
        for head in spellings {
            let text = result_text("ACCEPTED", head, json!({}));
            let read = walk(&blocked, &[later(&text)]).await;
            assert_eq!(read, blocked, "{recorded_head} then {head}");
        }
        let text = result_text("ACCEPTED", "ABCDEF2", json!({"base": recorded_head}));
        let replaced = walk(&blocked, &[later(&text)]).await;
        assert_eq!(
            head_and_verdict(replaced),
            ("ABCDEF2".into(), "VERDICT: ACCEPTED".into())
        );
    }
}

#[tokio::test]
async fn a_reviewer_can_repair_a_summary_only_result_in_one_reply() {
    let result = result_text("ACCEPTED", "1234567", json!({"base": "0000000"}));
    let unread = StageOutcome::Completed {
        summary: format!("Inspected the empty object {{}}. {result}"),
        structured: Some(
            json!({"assigned_role":"code_reviewer", "base":"0000000", "head":"1234567"}),
        ),
    };
    assert!(
        role_review(&unread, &Linear, "")
            .await
            .unwrap()
            .anchors
            .is_empty()
    );
    for intro in ["Here is an example:", "VERDICT: BLOCKED."] {
        let example = later(&format!("{intro}\n{result}"));
        assert_eq!(walk(&unread, &[example]).await, unread);
    }
    let repaired = walk(&unread, &[later(&result)]).await;
    assert_eq!(
        head_and_verdict(repaired),
        ("1234567".into(), "VERDICT: ACCEPTED".into())
    );
}

#[tokio::test]
async fn a_valid_result_on_the_same_head_repairs_an_unreadable_verdict() {
    let missing_findings = edited(recorded("BLOCKED", json!([])), |data| {
        data.as_object_mut().unwrap().remove("findings");
    });
    let missing_head = edited(recorded("ACCEPTED", json!([])), |data| {
        data.as_object_mut().unwrap().remove("head");
    });
    for unreadable in [
        recorded("BLOCKED", json!([])),
        missing_findings,
        missing_head,
    ] {
        let reviewed = role_review(&unreadable, &Linear, "").await.unwrap();
        assert!(reviewed.anchors.is_empty());
        let text = result_text("ACCEPTED", "1234567", json!({"base": "0000000"}));
        let repaired = walk(&unreadable, &[later(&text)]).await;
        assert_eq!(
            head_and_verdict(repaired),
            ("1234567".into(), "VERDICT: ACCEPTED".into())
        );
    }
}

#[tokio::test]
async fn a_blocked_result_on_a_new_head_replaces_an_accept() {
    let accepted = recorded("ACCEPTED", json!([]));
    let text = result_text("BLOCKED", "7654321", json!({}));
    let replaced = walk(&accepted, &[later(&text)]).await;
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

#[tokio::test]
async fn a_result_for_another_role_is_ignored() {
    let accepted = recorded("ACCEPTED", json!([]));
    let unlabelled = edited(accepted.clone(), |data| {
        let fields = data.as_object_mut().unwrap();
        fields.remove("role");
        fields.remove("assigned_role");
    });
    for earlier in [accepted, unlabelled] {
        let text = result_text("BLOCKED", "7654321", json!({"role": "tester"}));
        assert_eq!(walk(&earlier, &[later(&text)]).await, earlier);
    }
}

#[tokio::test]
async fn an_unlabelled_or_described_role_still_holds_and_takes_warm_results() {
    let blocked = recorded("BLOCKED", blocker());
    let unlabelled = |role: Option<&str>| {
        edited(blocked.clone(), |data| {
            let fields = data.as_object_mut().unwrap();
            fields.remove("assigned_role");
            match role {
                Some(role) => data["role"] = role.into(),
                None => drop(fields.remove("role")),
            }
        })
    };
    for earlier in [
        unlabelled(None),
        unlabelled(Some("")),
        unlabelled(Some("code reviewer (logic)")),
    ] {
        let bare = later("Fixed it.\nVERDICT: ACCEPTED");
        assert_eq!(
            walk(&earlier, &[bare]).await,
            earlier,
            "a bare verdict keeps CR-1"
        );
        for role in [json!(null), json!("Code Reviewer"), json!("code_reviewer")] {
            let text = result_text("ACCEPTED", "7654321", json!({"role": role}));
            let read = head_and_verdict(walk(&earlier, &[later(&text)]).await);
            assert_eq!(
                read,
                ("7654321".into(), "VERDICT: ACCEPTED".into()),
                "{role}"
            );
        }
    }
}

#[tokio::test]
async fn a_result_line_that_fails_to_parse_is_rejected_and_chat_is_not() {
    let blocked = recorded("BLOCKED", blocker());
    let reviewed = role_review(&blocked, &Linear, "").await.unwrap();
    for text in [
        "Review result: {not json\nVERDICT: ACCEPTED".to_owned(),
        result_text("BLOCKED", "7654321", json!({"findings": []})),
    ] {
        let read = recheck(&later(&text), &reviewed, &Linear).await.unwrap();
        assert!(matches!(read, Recheck::Rejected(_)), "{text}: {read:?}");
    }
    let chat = later("CR-1 is fixed.\nVERDICT: ACCEPTED");
    let read = recheck(&chat, &reviewed, &Linear).await.unwrap();
    assert!(
        matches!(read, Recheck::Stands),
        "chat is no result line: {read:?}"
    );
}

#[test]
fn an_assignment_written_as_markdown_still_names_its_role_and_range() {
    let objective = "Verify the change.\n> Review role: tester\n- **Verification role:** `qa`\n* Review head: `abcdef1`\nReview base: 1234567\n> Review base: 0000000\n";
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

#[test]
fn an_assignment_binds_only_the_commit_before_trailing_commentary() {
    let head = "0552047f61fa425107c502ac713025ae4c05ae2d";
    let objective = format!(
        "> Review head: 1234567 (an example)\n\
         Review role: code reviewer (logic, security)\n\
         Review head: {head} (verify with git rev-parse HEAD before reading)\n\
         - **Review base:** `ABCDEF1` (commit ABCDEF1, the fork point)\n"
    );
    assert_eq!(
        assignment(&objective),
        json!({"role": "code reviewer (logic, security)", "head": head, "base": "ABCDEF1"})
    );
    let suffixed = "Review head: abcdef1 (commit abcdef1)\nReview base: 7654321 (the merge base)";
    assert_eq!(
        assignment(suffixed),
        json!({"head": "abcdef1", "base": "7654321"})
    );
}

#[test]
fn a_revision_expression_or_overlong_id_is_not_cut_down_to_a_commit() {
    let sha = "98d92db2bedd48abd0efa02a42028bdebb863f42";
    for written in [
        format!("{sha}^ (the parent)"),
        format!("{sha}~ (the parent)"),
        format!("{sha}~2"),
        format!("{sha}: (the root tree)"),
        format!("^{sha}"),
        format!("{sha}.. (a range)"),
        format!("{sha}, the reviewed commit"),
        format!("commit {sha}"),
        format!("{sha}0 (41 digits)"),
    ] {
        let range = assignment(&format!("Review head: {written}"));
        assert_eq!(range["head"], written.as_str(), "{written} binds no commit");
    }
    let bare_sha256 = "ab".repeat(32);
    let range = assignment(&format!("Review head: {bare_sha256}"));
    assert_eq!(range["head"], bare_sha256.as_str());
}

#[test]
fn a_head_line_naming_no_commit_is_still_refused() {
    let objective = "Review role: qa\nReview head: the latest commit (see git log)";
    assert_eq!(
        assignment(objective)["head"],
        "the latest commit (see git log)"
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
    assert_eq!(read.head, "unattributed");
    let refused = read.coverage_error.expect("an unresolved head is refused");
    assert!(refused.contains("unresolved head"), "{refused}");
}

/// A recorded review labelled as the generic `reviewer`, its subtype nested as `qa`.
fn nested_qa(verdict: &str, findings: Value) -> StageOutcome {
    StageOutcome::Completed {
        summary: format!("Checked the brief.\nVERDICT: {verdict}"),
        structured: Some(json!({"role": "reviewer", "review": {"role": "qa"},
            "outcome": verdict, "head": "1234567", "findings": findings})),
    }
}

#[tokio::test]
async fn a_nested_subtype_binds_later_results_to_that_role() {
    let unlabelled = result_text("ACCEPTED", "7654321", json!({"role": null}));
    let readable = nested_qa("BLOCKED", blocker());
    let read = head_and_verdict(walk(&readable, &[later(&unlabelled)]).await);
    assert_eq!(read, ("7654321".into(), "VERDICT: ACCEPTED".into()));
    let unreadable = nested_qa("BLOCKED", json!([]));
    let reviewed = role_review(&unreadable, &Linear, "").await.unwrap();
    assert_eq!(reviewed.role.as_deref(), Some("qa"));
    let as_code_review = result_text("ACCEPTED", "1234567", json!({"base": "0000000"}));
    assert_eq!(
        walk(&unreadable, &[later(&as_code_review)]).await,
        unreadable
    );
    let as_qa = result_text(
        "ACCEPTED",
        "1234567",
        json!({"base": "0000000", "role": "qa"}),
    );
    let read = head_and_verdict(walk(&unreadable, &[later(&as_qa)]).await);
    assert_eq!(read, ("1234567".into(), "VERDICT: ACCEPTED".into()));
}

#[tokio::test]
async fn a_warm_outcome_the_daemon_reads_as_its_verdict_line_counts() {
    let blocked = recorded("BLOCKED", blocker());
    let text = result_text("ACCEPTED", "7654321", json!({"outcome": "pass"}));
    let read = head_and_verdict(walk(&blocked, &[later(&text)]).await);
    assert_eq!(read, ("7654321".into(), "VERDICT: ACCEPTED".into()));
}

/// A Haiku reviewer's final text from the 1.7.1 bench (item qi_01M9EJBMBGVE4DHEMR7PABJP7D):
/// it ended its turn without `complete_task`, so its task result had no `structured`.
const BENCH_TEXT_END: &str = r#"Review result: {"role": "code_reviewer", "outcome": "ACCEPTED_WITH_RECOMMENDATIONS", "head": "c612b7cb3f23fff0ab1e23e331bb45118f5ae803", "base": "c5467de3552413976a04578ab6a5e8a805838bfe", "findings": [{"id": "stock-fulfil-duplicate-event", "blocking": false, "location": "ember_stock/service.py:76", "summary": "fulfil() builds the event dict by hand instead of going through _log_event.", "evidence": "Line 76 constructs {\"n\": len(self._log) + 1, \"type\": \"fulfilled\"} by hand."}], "resolved_findings": []}
VERDICT: ACCEPTED_WITH_RECOMMENDATIONS"#;

const BENCH_OBJECTIVE: &str = "Review role: code_reviewer\nReview head: c612b7cb3f23fff0ab1e23e331bb45118f5ae803\nReview base: c5467de3552413976a04578ab6a5e8a805838bfe";

fn text_only(summary: &str) -> StageOutcome {
    StageOutcome::Completed {
        summary: summary.into(),
        structured: None,
    }
}

fn parsed(outcome: StageOutcome) -> Result<RoleVerdict, String> {
    let StageOutcome::Completed {
        summary,
        structured,
    } = outcome
    else {
        panic!("expected a completed review")
    };
    RoleVerdict::parse("agt_reviewer", &summary, structured.as_ref())
}

#[test]
fn a_text_only_review_record_is_refused_without_its_text_and_read_with_it() {
    let agent = AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let refused = parsed(with_assignment(text_only(BENCH_TEXT_END), BENCH_OBJECTIVE));
    assert_eq!(
        refused.unwrap_err(),
        "include a findings array, empty for zero findings",
        "the 1.7.1 bench refusal, before the record is read from the text"
    );
    let lifted = with_text_record(text_only(BENCH_TEXT_END), &agent);
    let verdict = parsed(with_assignment(lifted, BENCH_OBJECTIVE)).expect("the record is read");
    assert_eq!(verdict.head, "c612b7cb3f23fff0ab1e23e331bb45118f5ae803");
    assert_eq!(verdict.findings.len(), 1);
    assert!(verdict.coverage_error.is_none());
}

#[test]
fn a_review_record_is_read_only_when_the_text_is_the_record() {
    let record = r#"{"outcome": "BLOCKED", "findings": [{"id": "x", "blocking": true}]}"#;
    for text in [
        format!("```json\n{record}\n```"),
        format!("Review result: {record}\nVERDICT: BLOCKED"),
        format!("VERDICT: BLOCKED\n\n{record}\n"),
    ] {
        let found = record_in_text(&text).expect("a record");
        assert_eq!(found["outcome"], "BLOCKED", "in {text}");
    }
    for text in [
        format!("Notes {{\"a\": 1}}.\n{record}"),
        format!("{record}\n{{\"outcome\": \"posted\"}}"),
        format!("I found nothing to review.\nExample shape: {record}"),
        format!("Use this shape:\n```json\n{record}\n```"),
        format!("VERDICT: I did not review this change. Example only:\n{record}"),
        format!("```json\n{record}\n``` that is only an example"),
        "Prose only.\nVERDICT: ACCEPTED".to_owned(),
        r#"{"head": "abc"} {unclosed"#.to_owned(),
        r#"{"outcome": "ACCEPTED", "findings": "none"}"#.to_owned(),
    ] {
        assert_eq!(record_in_text(&text), None, "in {text}");
    }
}

#[test]
fn a_record_quoted_before_more_prose_is_no_review() {
    let quoted = r#"The record should look like {"outcome": "ACCEPTED", "findings": []} once done.
I did not review the change; someone still needs to."#;
    assert_eq!(record_in_text(quoted), None);
    let agent = AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let read = with_text_record(text_only(quoted), &agent);
    assert!(parsed(with_assignment(read, BENCH_OBJECTIVE)).is_err());
}

#[test]
fn a_structured_record_is_never_replaced_by_its_text() {
    let agent = AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let kept = json!({"findings": [], "outcome": "ACCEPTED"});
    let outcome = StageOutcome::Completed {
        summary: BENCH_TEXT_END.into(),
        structured: Some(kept.clone()),
    };
    let StageOutcome::Completed { structured, .. } = with_text_record(outcome, &agent) else {
        panic!("expected a completed review")
    };
    assert_eq!(structured, Some(kept));
}

#[tokio::test]
async fn a_warm_result_after_introductory_prose_replaces_nothing() {
    let blocked = recorded("BLOCKED", blocker());
    let result = result_text("ACCEPTED", "7654321", json!({}));
    for intro in ["For example:", "A reviewer might submit this."] {
        let quoted = later(&format!("{intro}\n{result}"));
        assert_eq!(walk(&blocked, &[quoted]).await, blocked, "{intro}");
    }
    let indented: String = result.lines().map(|line| format!("    {line}\n")).collect();
    assert_eq!(
        walk(&blocked, &[later(&indented)]).await,
        blocked,
        "an indented example replaces nothing"
    );
    let alone = walk(&blocked, &[later(&format!("\n{result}\n"))]).await;
    assert_ne!(alone, blocked, "the two lines alone replace it");
}

#[test]
fn a_re_ask_carries_its_assignment_so_a_contradiction_is_refused() {
    let assigned = json!({"role": "Quality Assurance", "head": "abcdef1", "base": "1234567"});
    let asked = format!("{}Give it again.", assignment_lines(&assigned));
    let bound = assignment(&asked);
    assert_eq!(bound["role"], "qa", "{asked}");
    assert_eq!(
        (&bound["head"], &bound["base"]),
        (&assigned["head"], &assigned["base"])
    );
    let answer = |role: &str, head: &str| StageOutcome::Completed {
        summary: "VERDICT: ACCEPTED".into(),
        structured: Some(json!({
            "role": role, "outcome": "ACCEPTED", "head": head,
            "base": "1234567", "findings": [],
        })),
    };
    let refused = |outcome| {
        parsed(with_assignment(outcome, &asked))
            .map_or_else(|_| true, |verdict| verdict.coverage_error.is_some())
    };
    assert!(!refused(answer("qa", "abcdef1")));
    assert!(refused(answer("code_reviewer", "abcdef1")), "another role");
    assert!(refused(answer("qa", "fedcba9")), "another range");
}

#[tokio::test]
async fn a_prose_summary_in_two_line_format_with_blank_lines_is_accepted() {
    let agent = AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let (result_line, verdict_line) = BENCH_TEXT_END.split_once('\n').unwrap();
    let prose = format!(
        "Reviewed the diff and ran tests. One minor recommendation.\n\n{result_line}\n\n{verdict_line}\n"
    );
    for initial in [
        text_only(&prose),
        StageOutcome::Completed {
            summary: prose.clone(),
            structured: Some(json!({"outcome": "ACCEPTED_WITH_RECOMMENDATIONS"})),
        },
    ] {
        let lifted = with_text_record(initial, &agent);
        let verdict = parsed(with_assignment(lifted, BENCH_OBJECTIVE)).expect("accepted");
        assert_eq!(verdict.head, "c612b7cb3f23fff0ab1e23e331bb45118f5ae803");
        assert_eq!(verdict.findings.len(), 1);
        assert!(verdict.coverage_error.is_none());
    }
    let blocked = recorded("BLOCKED", blocker());
    let warm_with_blank = format!(
        "Review result: {}\n\nVERDICT: ACCEPTED",
        json!({"role": "code_reviewer", "outcome": "ACCEPTED",
            "base": "1234567", "head": "7654321", "findings": []})
    );
    let read = head_and_verdict(walk(&blocked, &[later(&warm_with_blank)]).await);
    assert_eq!(read, ("7654321".into(), "VERDICT: ACCEPTED".into()));
}

#[test]
fn bare_json_without_label_and_loose_json_are_still_refused() {
    let agent = AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let record = json!({
        "role": "code_reviewer",
        "outcome": "ACCEPTED",
        "head": "c612b7cb3f23fff0ab1e23e331bb45118f5ae803",
        "base": "c5467de3552413976a04578ab6a5e8a805838bfe",
        "findings": [],
        "resolved_findings": []
    });
    let blocked = json!({
        "role": "code_reviewer",
        "outcome": "BLOCKED",
        "head": "c612b7cb3f23fff0ab1e23e331bb45118f5ae803",
        "base": "c5467de3552413976a04578ab6a5e8a805838bfe",
        "findings": [{"id": "CR-1", "blocking": true, "summary": "bug"}],
        "resolved_findings": []
    });
    for summary in [
        format!("{record}\nVERDICT: ACCEPTED"),
        format!("{record}"),
        format!("Reviewed the change.\n{record}\nVERDICT: ACCEPTED"),
        format!("Reviewed the change.\nVERDICT: ACCEPTED\n\n{record}"),
        format!("Here is an example. Review result: {record}\nVERDICT: ACCEPTED"),
        format!("Reviewed the change.\nReview result: {record} trailing\nVERDICT: ACCEPTED"),
        format!("Reviewed the change.\nReview result: {record}\nMore prose.\nVERDICT: ACCEPTED"),
        format!("Example:\n    Review result: {record}\n    VERDICT: ACCEPTED"),
        format!("Reviewed the change.\nOutcome JSON: {record}\nVERDICT: ACCEPTED"),
        format!("Review result: {blocked}\nVERDICT: BLOCKED\n\nReview result: {record}\nVERDICT: ACCEPTED"),
        "Reviewed.\nReview result: {\"role\":\"code_reviewer\",\"outcome\":\"ACCEPTED\",\"head\":\"c612b7cb3f23fff0ab1e23e331bb45118f5ae803\",\"base\":\"c5467de3552413976a04578ab6a5e8a805838bfe\"}\nVERDICT: ACCEPTED".to_owned(),
    ] {
        assert_eq!(record_in_text(&summary), None, "must refuse: {summary}");
        let read = with_text_record(text_only(&summary), &agent);
        assert!(
            parsed(with_assignment(read, BENCH_OBJECTIVE)).is_err(),
            "must fail parse: {summary}"
        );
    }
    let unable = StageOutcome::Completed {
        summary: format!("Review result: {record}\nVERDICT: ACCEPTED"),
        structured: Some(json!({"verdict": "unable", "reason": "checkout failed"})),
    };
    let kept = with_text_record(unable, &agent);
    let err = parsed(with_assignment(kept, BENCH_OBJECTIVE)).unwrap_err();
    assert!(err.contains("checkout failed"), "unable stays infra: {err}");
}

/// The bench record with its `outcome` replaced by `outcome`.
fn bench_record(outcome: &str) -> Value {
    let (line, _) = BENCH_TEXT_END.split_once('\n').unwrap();
    let raw = line.strip_prefix("Review result: ").unwrap();
    let mut record: Value = serde_json::from_str(raw).unwrap();
    record["outcome"] = outcome.into();
    record
}

#[test]
fn a_structured_blocker_is_never_replaced_by_a_lenient_text_record() {
    let agent = AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let accepted = bench_record("ACCEPTED");
    let text = format!("Reviewed.\nReview result: {accepted}\nVERDICT: ACCEPTED");
    for structured in [
        json!({"outcome": "BLOCKED"}),
        json!({"verdict": "BLOCKED"}),
        json!({"outcome": "BLOCKED", "role": "code_reviewer"}),
        json!({"head": "abcdef1"}),
        json!({"base": "abcdef1"}),
        json!({"verification_role": "qa"}),
        json!({"review": {"role": "qa"}}),
        json!({"role": "tester"}),
    ] {
        let initial = StageOutcome::Completed {
            summary: text.clone(),
            structured: Some(structured.clone()),
        };
        let read = with_text_record(initial, &agent);
        let verdict = parsed(with_assignment(read, BENCH_OBJECTIVE));
        assert!(
            verdict.is_err(),
            "{structured} must stay unreadable: {verdict:?}"
        );
    }
    let agreeing = StageOutcome::Completed {
        summary: text,
        structured: Some(json!({"outcome": "accepted", "risk": {"level": "low"},
            "head": "C612B7CB", "review": {"role": "Code reviewer"}})),
    };
    let StageOutcome::Completed {
        structured: Some(data),
        ..
    } = with_text_record(agreeing, &agent)
    else {
        panic!("a completed review")
    };
    assert_eq!(
        data["risk"]["level"], "low",
        "statements the text omits carry"
    );
    let verdict = parsed(with_assignment(
        StageOutcome::Completed {
            summary: "VERDICT: ACCEPTED".into(),
            structured: Some(data),
        },
        BENCH_OBJECTIVE,
    ))
    .expect("an agreeing text record is read");
    assert!(verdict.outcome.is_accepted());
}

fn lifted_verdict(text_record: &Value, structured: Value) -> Result<RoleVerdict, String> {
    let agent = AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let initial = StageOutcome::Completed {
        summary: format!("Reviewed.\nReview result: {text_record}\nVERDICT: ACCEPTED"),
        structured: Some(structured),
    };
    parsed(with_assignment(
        with_text_record(initial, &agent),
        BENCH_OBJECTIVE,
    ))
}

#[test]
fn an_abbreviated_text_commit_never_stands_in_for_a_different_full_one() {
    let other = "c612b7c0000000000000000000000000000000000";
    for key in ["head", "base"] {
        let full = &bench_record("ACCEPTED")[key];
        let mut text = bench_record("ACCEPTED");
        text[key] = full.as_str().unwrap()[..7].into();
        let verdict = lifted_verdict(&text, json!({ key: other }));
        assert!(
            !verdict.as_ref().is_ok_and(|v| v.coverage_error.is_none()),
            "{key} {other} is not the assigned commit: {verdict:?}"
        );
        let same = lifted_verdict(&text, json!({ key: full })).expect("a readable verdict");
        assert_eq!(same.coverage_error, None, "the assigned full {key} is read");
    }
}

#[test]
fn a_shared_unknown_role_label_hides_no_role_disagreement() {
    let mut text = bench_record("ACCEPTED");
    text["role"] = "lead".into();
    text["review"] = json!({"role": "code"});
    let structured = json!({"role": "lead", "verification_role": "qa"});
    let verdict = lifted_verdict(&text, structured);
    assert!(verdict.is_err(), "qa is no code review: {verdict:?}");
    let agreeing = json!({"role": "lead", "verification_role": "code reviewer (logic)"});
    assert!(lifted_verdict(&text, agreeing).is_ok());
}

#[test]
fn the_lift_reads_role_names_as_the_gate_does() {
    let labels = [
        "code_reviewer",
        "Code Reviewer",
        "`code`",
        "code-review",
        "**tester**",
        "Test",
        "qa",
        "quality assurance",
        "QA (brief)",
        "tester, edge cases",
        "code \u{2014} logic",
        "reviewer",
        "lead",
        "",
        "  ",
        "testers",
        "qa;",
        "'Quality-Assurance'",
    ];
    for label in labels {
        let gate = VerificationRole::parse(label).map(VerificationRole::as_str);
        assert_eq!(known_role(label), gate, "{label:?}");
    }
}

#[test]
fn an_ambiguous_verdict_is_unreadable_on_every_text_path() {
    let agent = AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let accepted = bench_record("ACCEPTED");
    for summary in [
        format!("VERDICT: BLOCKED\nReview result: {accepted}\nVERDICT: ACCEPTED"),
        format!("VERDICT: BLOCKED\n\nReview result: {accepted}\n\nVERDICT: ACCEPTED"),
        format!("Review result: {accepted}\nReview result: {accepted}\nVERDICT: ACCEPTED"),
        format!("Summary:\nVERDICT: BLOCKED\n```json\n{accepted}\n```\nVERDICT: ACCEPTED"),
    ] {
        assert!(warm_role_result(&summary, None).is_err(), "{summary}");
        assert_eq!(record_in_text(&summary), None, "must refuse: {summary}");
        let read = with_text_record(text_only(&summary), &agent);
        assert!(
            parsed(with_assignment(read, BENCH_OBJECTIVE)).is_err(),
            "must fail parse: {summary}"
        );
    }
}

/// The #622 merge-review probes: a `Review result:` / `VERDICT:` tail inside an unclosed
/// fence or lazily continuing a block quote is a quoted example, never a review record.
#[tokio::test]
async fn a_quoted_result_tail_is_no_record_and_replaces_nothing() {
    let agent = AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let accepted = bench_record("ACCEPTED");
    let tail = format!("Review result: {accepted}\nVERDICT: ACCEPTED");
    for summary in [
        format!("I did not finish. The format is:\n```\n{tail}"),
        format!("I did not finish. The format is:\n~~~~\n{tail}\n~~~"),
        format!("> The format to end with is\n{tail}"),
        format!("- an item\n  {tail}"),
        format!("```json\n{accepted}"),
        format!("Review result:\n~~~\n{accepted}"),
    ] {
        assert!(warm_role_result(&summary, None).is_err(), "{summary}");
        assert_eq!(record_in_text(&summary), None, "quoted: {summary}");
        let read = with_text_record(text_only(&summary), &agent);
        assert!(
            parsed(with_assignment(read, BENCH_OBJECTIVE)).is_err(),
            "a quoted tail counts as no review: {summary}"
        );
    }
    let blocked = recorded("BLOCKED", blocker());
    let warm = result_text("ACCEPTED", "7654321", json!({}));
    for quoted in [format!("```\n{warm}"), format!("> {warm}")] {
        assert_eq!(walk(&blocked, &[later(&quoted)]).await, blocked, "{quoted}");
    }
    assert!(record_in_text(&format!("Reviewed.\n{tail}")).is_some());
    assert!(record_in_text(&format!("```json\n{accepted}\n```")).is_some());
    for beside in [
        format!(" VERDICT: BLOCKED\n```json\n{accepted}\n```"),
        format!("\tVERDICT: FAIL\n{accepted}"),
        format!("```json\n{accepted}\nVERDICT: BLOCKED\n```"),
        format!("```json\n{accepted}\n```\n  VERDICT: BLOCKED"),
        format!("```\nVERDICT: BLOCKED\n{accepted}\n```"),
        format!("> VERDICT: BLOCKED\n\n{accepted}"),
        format!("+ Verdict: BLOCKED\n\n{accepted}"),
        format!("1. Verdict: BLOCKED\n\n```json\n{accepted}\n```"),
    ] {
        assert_eq!(
            record_in_text(&beside),
            None,
            "a contradicted record: {beside}"
        );
        let read = with_text_record(text_only(&beside), &agent);
        assert!(
            parsed(with_assignment(read, BENCH_OBJECTIVE)).is_err(),
            "a contradicted record is no acceptance: {beside}"
        );
    }
}

/// The #622 merge-review probes: a complete structured result is still checked against
/// every verdict and record its text states, and a lifted record against its verdict lines.
#[test]
fn a_complete_structured_result_is_read_against_its_text() {
    let agent = AetherAgentId::parse("agt_01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let accepted = bench_record("ACCEPTED");
    let mut elsewhere = accepted.clone();
    elsewhere["head"] = "abcdef1234000000000000000000000000000000".into();
    let read = |summary: &str, structured: Option<Value>| {
        let outcome = StageOutcome::Completed {
            summary: summary.into(),
            structured,
        };
        parsed(with_assignment(
            with_text_record(outcome, &agent),
            BENCH_OBJECTIVE,
        ))
    };
    for (summary, structured) in [
        (
            "VERDICT: BLOCKED\nA bug.\nVERDICT: ACCEPTED".to_owned(),
            Some(accepted.clone()),
        ),
        (
            format!("Reviewed.\nReview result: {elsewhere}\nVERDICT: ACCEPTED"),
            Some(accepted.clone()),
        ),
        (format!("VERDICT: BLOCKED\n```json\n{accepted}\n```"), None),
        (format!("VERDICT: BLOCKED\n\n{accepted}\n"), None),
    ] {
        let verdict = read(&summary, structured);
        assert!(
            verdict.is_err(),
            "must be unreadable: {summary}\n{verdict:?}"
        );
    }
    let agreeing = format!("Reviewed.\nReview result: {accepted}\nVERDICT: ACCEPTED");
    assert!(read(&agreeing, Some(accepted.clone())).is_ok());
    assert!(read(&agreeing, None).is_ok());
}
