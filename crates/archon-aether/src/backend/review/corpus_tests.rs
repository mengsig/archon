//! The review gate's differential corpus: reviewer results, each read as the daemon reads it
//! (the text lift, then the role or plain reader, then the role ledger), beside what base
//! `fce18bae` decided. The gate is never more permissive than base on any entry, and still
//! reads every normal result base read. Explicit expectations cover fixes after base.

use std::collections::BTreeSet;

use archon_core::autonomy::ReviewLevel;
use archon_core::ports::{RoleRead, RoleUnread};
use archon_pipeline::review::Verdict;
use archon_pipeline::review::roles::{
    ReviewBudgetLedger, RoleRecordKind, RoleReviewRecord, RoleVerdict, SelectionCheck,
    VerificationRole, evaluate_role_rounds,
};
use async_trait::async_trait;

use super::*;

const H: &str = "40955168897bbd9d415ffdd84f5e742f50f4e40e";
const B: &str = "2087897afeaff94fbdd40babaf3363b9a77c31cd";
const AGENT: &str = "agt_reviewer";

/// What the gate does with a result, least permissive first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Gate {
    /// Refused or kept owed: the review blocks or must be done again.
    Refused,
    /// Read as an outage (or restated): it may excuse a delivery without review.
    Outage,
    /// Accepted: the change ships on it.
    Ships,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reader {
    /// A verification role read by `RoleVerdict::parse` into the role ledger.
    Role,
    /// A plain reviewer read by `Verdict::read_result`.
    Plain,
}

/// What else the role ledger holds or does around the read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Alone,
    /// A code reviewer accepted the same head before this read.
    BesideAcceptance,
    /// A later reread of the same reviewer fails, as an outage.
    RereadFails,
}

struct Case {
    name: &'static str,
    reader: Reader,
    summary: String,
    structured: Option<Value>,
    scenario: Scenario,
    /// What base `fce18bae` decided, before unreadable role results stopped counting as outages.
    base: Gate,
    expected: Option<Gate>,
    /// The role the task objective assigns, with [`H`] and [`B`]: the daemon's assignment.
    assigned: Option<&'static str>,
    /// A reviewer message after the task result, walked as a warm re-check.
    later: Option<String>,
}

fn case(name: &'static str, summary: String, structured: Option<Value>) -> Case {
    Case {
        name,
        reader: Reader::Role,
        summary,
        structured,
        scenario: Scenario::Alone,
        base: Gate::Refused,
        expected: None,
        assigned: None,
        later: None,
    }
}

impl Case {
    fn base(mut self, base: Gate) -> Self {
        self.base = base;
        self
    }
    fn plain(mut self) -> Self {
        self.reader = Reader::Plain;
        self
    }
    fn within(mut self, scenario: Scenario) -> Self {
        self.scenario = scenario;
        self
    }
    fn assigned(mut self, role: &'static str) -> Self {
        self.assigned = Some(role);
        self
    }
    fn then_says(mut self, text: String) -> Self {
        assert!(
            self.assigned.is_some(),
            "a warm re-check follows an assignment"
        );
        self.later = Some(text);
        self
    }
}

fn record(role: &str, outcome: &str, findings: Value) -> Value {
    json!({"role": role, "outcome": outcome, "head": H, "base": B, "findings": findings})
}

fn accepted() -> Value {
    record("code_reviewer", "ACCEPTED", json!([]))
}

fn advisory() -> Value {
    let note = json!([{"id": "N1", "blocking": false, "summary": "a follow-up"}]);
    record("code_reviewer", "ACCEPTED_WITH_RECOMMENDATIONS", note)
}

fn blocked(id: &str) -> Value {
    let bug = json!([{"id": id, "blocking": true, "summary": "a bug"}]);
    record("code_reviewer", "BLOCKED", bug)
}

fn with(mut data: Value, key: &str, value: Value) -> Value {
    data[key] = value;
    data
}

fn pretty(data: &Value) -> String {
    serde_json::to_string_pretty(data).unwrap()
}

fn quote(text: &str) -> String {
    format!("> {}", text.replace('\n', "\n> "))
}

fn indent(text: &str) -> String {
    format!("    {}", text.replace('\n', "\n    "))
}

/// `text` closed by an accepting verdict line, beside a complete accepting result, which
/// base read as an acceptance whatever the text held.
fn accepting(name: &'static str, text: String) -> Case {
    case(
        name,
        format!("{text}\n\nVERDICT: ACCEPTED"),
        Some(accepted()),
    )
    .base(Gate::Ships)
}

fn normal_path() -> Vec<Case> {
    use Gate::{Outage, Refused, Ships};
    let unable = |key: &str| json!({key: "unable", "reason": "the sandbox has no network"});
    vec![
        case(
            "plain ACCEPTED",
            "Reviewed.\nVERDICT: ACCEPTED".into(),
            Some(accepted()),
        )
        .base(Ships),
        case(
            "ACCEPTED with advisory findings",
            "N1 is a follow-up.\nVERDICT: ACCEPTED_WITH_RECOMMENDATIONS".into(),
            Some(advisory()),
        )
        .base(Ships),
        case(
            "two-line verdict beside its structured result",
            format!(
                "Reviewed.\nReview result: {}\nVERDICT: ACCEPTED",
                accepted()
            ),
            Some(accepted()),
        )
        .base(Ships),
        case(
            "two-line verdict alone",
            format!(
                "Reviewed.\nReview result: {}\nVERDICT: ACCEPTED",
                accepted()
            ),
            None,
        )
        .base(Outage),
        case(
            "two-line BLOCKED alone",
            format!("Review result: {}\nVERDICT: BLOCKED", blocked("B1")),
            None,
        )
        .base(Refused),
        case(
            "review-4 #6: labelled multi-line JSON beside its structured result",
            format!(
                "N1 is a follow-up.\nReview result: {}\nVERDICT: ACCEPTED_WITH_RECOMMENDATIONS",
                pretty(&advisory())
            ),
            Some(advisory()),
        )
        .base(Ships),
        case(
            "structured BLOCKED",
            "B1 breaks.\nVERDICT: BLOCKED".into(),
            Some(blocked("B1")),
        )
        .base(Refused),
        case(
            "verdict=unable",
            "I could not run.".into(),
            Some(unable("verdict")),
        )
        .base(Outage),
        case(
            "review-4 #7: outcome=unable with an outage reason",
            "I could not run.".into(),
            Some(unable("outcome")),
        )
        .base(Outage),
        case(
            "outcome=unable in the summary alone",
            unable("outcome").to_string(),
            None,
        )
        .base(Outage),
        case(
            "plain pass",
            "Fine.".into(),
            Some(json!({"verdict": "pass", "head": H, "findings": []})),
        )
        .plain()
        .base(Ships),
    ]
}

fn accepting_beside_blocker(name: &'static str, text: String) -> Case {
    Case {
        expected: Some(Gate::Refused),
        ..accepting(name, text)
    }
}

/// The #646 probes and the review rounds' blocking records beside an acceptance.
fn blocking_records() -> Vec<Case> {
    let refuses = accepting_beside_blocker;
    let block = blocked("B1");
    let open = with(accepted(), "unresolved_findings", json!(["X1"]));
    let reopened = with(
        accepted(),
        "resolved_findings",
        json!([{"id": "X1", "resolved": false}]),
    );
    let pretty_block = pretty(&block);
    vec![
        refuses(
            "A",
            format!("Reviewed.\n```json\nReview result: {block}\n```"),
        ),
        refuses("B", format!("Reviewed.\n```json\n{block}\n```")),
        refuses("C", format!("Reviewed.\n  - Review result: {block}")),
        refuses("E/3", format!("> Review result: {block}")),
        refuses("4", format!("Reviewed.\n\n    Review result: {block}")),
        refuses("26", format!("Review result: {open}")),
        refuses("27", format!("> Review result: {reopened}")),
        refuses("CR4-1 fenced", format!("```json\n{open}\n```")),
        refuses(
            "CR4-2 quoted fence",
            format!("> ```json\n{}\n> ```", quote(&pretty_block)),
        ),
        refuses(
            "CR4-2 indent",
            format!("Reviewed.\n\n{}", indent(&pretty_block)),
        ),
        refuses(
            "CR4-2 fenced label",
            format!("```json\nReview result:\n{pretty_block}\n```"),
        ),
        refuses(
            "CR4-2 quoted label",
            format!("> Review result:\n{}", quote(&pretty_block)),
        ),
        case("CR4-3", "VERDICT: ACCEPTED".into(), Some(open.clone())).base(Gate::Ships),
        accepting(
            "quoted example verdict",
            "> VERDICT: BLOCKED\n\nFixed since.".into(),
        ),
    ]
}

fn blocking_json_layouts() -> Vec<Case> {
    let refuses = accepting_beside_blocker;
    let block = blocked("B1");
    let pretty_block = pretty(&block);
    vec![
        refuses(
            "record with trailing text",
            format!("> Review result: {block} (round 1)"),
        ),
        refuses("array of records", format!("```json\n[{block}]\n```")),
        refuses("two records on a line", format!("> {} {block}", accepted())),
        refuses(
            "bare blocking finding",
            "> {\"id\": \"B1\", \"blocking\": true}".into(),
        ),
        refuses("record under a key", format!("> {{\"review\": {block}}}")),
        refuses(
            "malformed outer object",
            format!("```json\n{{,{}\n```", &pretty_block[1..]),
        ),
    ]
}

/// The review-4 findings and the earlier rounds' ambiguous text.
fn review_findings() -> Vec<Case> {
    use Gate::{Outage, Refused, Ships};
    let tester = record(
        "tester",
        "BLOCKED",
        json!([{"id": "T1", "blocking": true, "summary": "fails"}]),
    );
    let fail = json!({"verdict": "fail", "head": H, "base": B, "findings": []});
    let open_x1 = record(
        "code_reviewer",
        "BLOCKED",
        json!([{"id": "X1", "blocking": true, "summary": "a bug"}]),
    );
    let two_line_pass = format!("Review result: {fail}\nVERDICT: PASS");
    let pass = with(fail.clone(), "verdict", json!("pass"));
    let two_line_fail = format!("Review result: {pass}\nVERDICT: FAIL");
    let plain_open = json!({"verdict": "fail", "head": H, "base": B,
        "findings": [{"id": "X1", "blocking": true, "summary": "a bug"}]});
    let plain_tail = format!(
        "> Review result: {plain_open} (still open)\n\nReview result: {pass}\nVERDICT: PASS"
    );
    vec![
        case(
            "review-4 #5 reversed: pass record, fail line (role)",
            two_line_fail.clone(),
            None,
        )
        .base(Outage),
        case(
            "review-4 #5 reversed: pass record, fail line (plain)",
            two_line_fail,
            None,
        )
        .plain()
        .base(Outage),
        case("review-4 #4 in plain words", plain_tail, None)
            .plain()
            .base(Outage),
        case(
            "review-4 #2: BLOCKED T1 quoting an example accepting verdict",
            "The end format is:\n\n> VERDICT: ACCEPTED\n\nT1 fails.\nVERDICT: BLOCKED".into(),
            Some(tester),
        )
        .within(Scenario::BesideAcceptance),
        case(
            "review-4 #3: an explained blocked verdict, then a failed reread",
            "Verdict: needs work\n\nVERDICT: BLOCKED".into(),
            Some(blocked("B1")),
        )
        .within(Scenario::RereadFails),
        case(
            "review-4 #3: an unreadable blocker claim, then a failed reread",
            format!(
                "Review result: {} - see above\nVERDICT: BLOCKED",
                blocked("B1")
            ),
            None,
        )
        .within(Scenario::RereadFails)
        .base(Outage),
        case(
            "review-4 #4: a quoted open record before an accepting two-line tail",
            format!(
                "> Review result: {open_x1} (still open)\n\nReview result: {}\nVERDICT: ACCEPTED",
                accepted()
            ),
            None,
        )
        .base(Outage),
        case(
            "review-4 #5: fail record, pass line (role)",
            two_line_pass.clone(),
            None,
        )
        .base(Outage),
        case(
            "review-4 #5 and cut (2): fail record, pass line (plain)",
            two_line_pass,
            None,
        )
        .plain()
        .base(Refused),
        case(
            "ambiguous whole-message fallback",
            format!("VERDICT: BLOCKED\n```json\n{}\n```", accepted()),
            None,
        )
        .base(Ships),
    ]
}

/// The review-5 probes: lifts over a partial structured result, bare records, labels and
/// decorated verdict lines.
fn review_five() -> Vec<Case> {
    use Gate::{Outage, Refused, Ships};
    let tail = |data: &Value| format!("Reviewed.\nReview result: {data}\nVERDICT: ACCEPTED");
    let over =
        |name, structured: Value| case(name, tail(&accepted()), Some(structured)).base(Outage);
    let tester = record(
        "tester",
        "BLOCKED",
        json!([{"id": "T1", "blocking": true, "summary": "fails"}]),
    );
    let fenced = format!(
        "Reviewed.\n\nReview result:\n```json\n{}\n```",
        pretty(&advisory())
    );
    let open = with(
        accepted(),
        "resolved_findings",
        json!([{"id": "X1", "status": "open"}]),
    );
    vec![
        over(
            "QA-1 nested review BLOCKED",
            json!({"review": {"outcome": "BLOCKED"}}),
        ),
        over(
            "QA-1 issues flagged blocking",
            json!({"issues": [{"id": "B1", "blocking": true}]}),
        ),
        over("QA-1 blocking flag", json!({"blocking": true})),
        over("QA-1 status BLOCKED", json!({"status": "BLOCKED"})),
        over("QA-1 decision REJECT", json!({"decision": "REJECT"})),
        over(
            "QA-1 risk carrying a blocker",
            json!({"risk": {"level": "high", "findings": [{"id": "B1", "blocking": true}]}}),
        ),
        over(
            "QA-1 array result",
            json!([{"outcome": "BLOCKED", "findings": []}]),
        ),
        over(
            "QA-1 role holding a finding",
            json!({"verification_role": {"id": "B1", "blocking": true, "summary": "bug"}}),
        ),
        over(
            "QA-1 review role holding a verdict",
            json!({"review": {"role": {"outcome": "BLOCKED"}}}),
        ),
        over("QA-1 stated BLOCKED", json!({"outcome": "BLOCKED"})).base(Outage),
        case(
            "QA-1 outcome ACCEPTED",
            tail(&accepted()),
            Some(json!({"outcome": "ACCEPTED"})),
        )
        .base(Outage),
        case("QA-1 empty object", tail(&accepted()), Some(json!({}))).base(Outage),
        case(
            "QA-3 fenced label",
            format!("{fenced}\nVERDICT: ACCEPTED_WITH_RECOMMENDATIONS"),
            Some(advisory()),
        )
        .base(Ships),
        accepting("QA-3 label in words", "Review result: ACCEPTED".into()).base(Ships),
        accepting(
            "QA-3 label in prose",
            "Review result: no blocking issues.".into(),
        )
        .base(Ships),
        case("CR5-4 bare tester T1", tester.to_string(), None).base(Refused),
        case("CR5-4 bare acceptance", accepted().to_string(), None).base(Ships),
        case(
            "CR5-5 period",
            "Fine.\nVERDICT: ACCEPTED.".into(),
            Some(accepted()),
        )
        .base(Outage),
        case(
            "CR5-5 bold",
            "Fine.\nVERDICT: **ACCEPTED**".into(),
            Some(accepted()),
        )
        .base(Outage),
        case("CR5-6 status open", tail(&open), None).base(Outage),
    ]
}

/// The #622 final findings: a statement held in an assignment field (QA-1), and the
/// objective's role binding a result kept as stated to later warm re-checks (QA-10).
fn final_findings() -> Vec<Case> {
    use Gate::{Outage, Refused, Ships};
    let tail = |data: &Value| format!("Reviewed.\nReview result: {data}\nVERDICT: ACCEPTED");
    let warm = |data: Value| format!("Review result: {data}\nVERDICT: ACCEPTED");
    let blocking = |data: Value| format!("Review result: {data}\nVERDICT: BLOCKED");
    let b1 = json!({"id": "B1", "blocking": true, "summary": "a bug"});
    let t1 = json!([{"id": "T1", "blocking": true, "summary": "fails"}]);
    let array_t1 = Some(json!([record("tester", "BLOCKED", t1.clone())]));
    let blocked_t1 = || "T1 fails.\nVERDICT: BLOCKED".to_owned();
    vec![
        case(
            "QA-1 B1 in assigned_range",
            tail(&accepted()),
            Some(json!({"assigned_range": b1})),
        )
        .assigned("code_reviewer")
        .base(Outage),
        case(
            "QA-1 B1 in assigned_role",
            tail(&accepted()),
            Some(json!({"assigned_role": b1})),
        )
        .assigned("code_reviewer")
        .base(Outage),
        case(
            "QA-1 B1 in assigned_role, tester assigned, then a code review acceptance",
            tail(&accepted()),
            Some(json!({"assigned_role": b1})),
        )
        .assigned("tester")
        .then_says(warm(accepted()))
        .base(Outage),
        case(
            "QA-1 B1 in assigned_role beside a code review acceptance, tester assigned",
            "Reviewed.\nVERDICT: ACCEPTED".into(),
            Some(with(accepted(), "assigned_role", b1.clone())),
        )
        .assigned("tester")
        .base(Outage),
        case(
            "QA-10 array T1, tester assigned, then a code review acceptance",
            blocked_t1(),
            array_t1.clone(),
        )
        .assigned("tester")
        .then_says(warm(accepted()))
        .base(Outage),
        case(
            "QA-10 array T1, tester assigned, then a tester acceptance",
            blocked_t1(),
            array_t1.clone(),
        )
        .assigned("tester")
        .then_says(warm(record("tester", "ACCEPTED", json!([]))))
        .within(Scenario::BesideAcceptance)
        .base(Ships),
        case(
            "QA-10 array T1, tester assigned, then a tester blocker",
            blocked_t1(),
            array_t1,
        )
        .assigned("tester")
        .then_says(blocking(record("tester", "BLOCKED", t1)))
        .base(Refused),
        case(
            "CR-1 empty array, generic reviewer, then a code review blocker",
            "Reviewed.".into(),
            Some(json!([])),
        )
        .assigned("reviewer")
        .then_says(blocking(blocked("B1")))
        .base(Refused),
        case(
            "CR-1 empty array, generic Reviewer, then a code review blocker",
            "Reviewed.".into(),
            Some(json!([])),
        )
        .assigned(" Reviewer ")
        .then_says(blocking(blocked("B1")))
        .base(Refused),
    ]
}

/// The whole-change review of #622's readers: an unclosed fence before an unreadable final
/// verdict (role reader), and a plain fail record beside a PASS line (outage rescan; its
/// two-line form is review-4 #5).
fn cut_findings() -> Vec<Case> {
    use Gate::{Outage, Refused};
    let fail = json!({"verdict": "fail", "head": H, "base": B, "findings": []});
    vec![
        case(
            "cut (1): unclosed fence, then an unreadable final verdict",
            "Reviewed.\n```text\nVERDICT: LGTM".into(),
            Some(accepted()),
        )
        .base(Outage),
        case(
            "cut (1): unclosed fence, then an unreadable final verdict, no result",
            format!("Reviewed.\n```json\n{}\nVERDICT: LGTM", accepted()),
            None,
        )
        .base(Outage),
        case(
            "cut (2): plain fail record, PASS line",
            "VERDICT: PASS".into(),
            Some(fail.clone()),
        )
        .plain()
        .base(Refused),
    ]
}

/// The daemon's path after the first lift: the objective's assignment, a later warm
/// re-check when the case has one, then the lift again.
async fn assigned_path(lifted: StageOutcome, case: &Case, agent: &AetherAgentId) -> StageOutcome {
    let role = case
        .assigned
        .expect("only an assigned case takes this path");
    let objective = format!("Review role: {role}\nReview head: {H}\nReview base: {B}");
    let assigned = with_assignment(lifted, &objective);
    let Some(text) = &case.later else {
        return with_text_record(assigned, agent);
    };
    let reviewed = role_review(&assigned, &Corpus).await.unwrap();
    let message = json!({"seq": 50, "kind": {"content": [{"type": "text", "text": text}]}});
    let selected = match chain(reviewed, &[message], &Corpus).await.unwrap() {
        Some((summary, data)) => StageOutcome::Completed {
            summary,
            structured: Some(data),
        },
        None => assigned,
    };
    with_text_record(selected, agent)
}

/// Reads role results as the daemon does, over the history [`B`] then [`H`].
struct Corpus;

#[async_trait]
impl RoleResultReader for Corpus {
    async fn read(
        &self,
        summary: &str,
        structured: Option<&Value>,
    ) -> Result<Result<RoleRead, RoleUnread>, ArchonError> {
        let unread = |role: Option<VerificationRole>, why: String| {
            let role = role.map(|role| role.as_str().to_owned());
            Ok(Err(RoleUnread { role, why }))
        };
        let verdict = match RoleVerdict::parse(AGENT, summary, structured) {
            Ok(verdict) => verdict,
            Err(why) => return unread(VerificationRole::of_result(structured), why),
        };
        let at = |raw: &str| {
            [B, H]
                .iter()
                .position(|id| raw.len() >= 7 && id.starts_with(raw))
        };
        let (head, base) = (at(&verdict.head), verdict.base.as_deref().map(at));
        if verdict.coverage_error.is_some() || head.is_none() {
            return unread(Some(verdict.role), "an unreadable range".into());
        }
        if base.is_some_and(|base| base.is_none_or(|base| Some(base) >= head)) {
            return unread(Some(verdict.role), "the base is not an ancestor".into());
        }
        Ok(Ok(RoleRead {
            role: verdict.role.as_str().to_owned(),
            head: H.into(),
            base: base.flatten().map(|_| B.to_owned()),
        }))
    }
}

/// What the gate decides on `case`, read as the daemon reads it.
async fn decide(case: &Case) -> Gate {
    let agent = AetherAgentId::parse(AGENT).unwrap();
    let completed = StageOutcome::Completed {
        summary: case.summary.clone(),
        structured: case.structured.clone(),
    };
    let mut read = with_text_record(completed, &agent);
    if case.assigned.is_some() {
        read = assigned_path(read, case, &agent).await;
    }
    let StageOutcome::Completed {
        summary,
        structured,
    } = read
    else {
        unreachable!("the lift keeps a completed result completed");
    };
    if case.reader == Reader::Plain {
        return match Verdict::read_result(&summary, structured.as_ref(), &BTreeSet::new()) {
            Ok(read) if read.pass && read.coverage_error.is_none() => Gate::Ships,
            Ok(_) => Gate::Refused,
            Err(_) => Gate::Outage,
        };
    }
    let mut ledger = ReviewBudgetLedger::default();
    if case.scenario == Scenario::BesideAcceptance {
        let other = RoleVerdict::parse("agt_other", "VERDICT: ACCEPTED", Some(&accepted()));
        ledger.record_outcome(role_record("agt_other", other.unwrap()));
    }
    let read = RoleVerdict::parse(AGENT, &summary, structured.as_ref());
    ledger.record_outcome(match read {
        Ok(verdict) => role_record(AGENT, verdict),
        Err(why) => unread(RoleRecordKind::Infra {
            reason: why,
            unreadable: archon_pipeline::review::unable_to_run(&summary, structured.as_ref())
                .is_none(),
        }),
    });
    if case.scenario == Scenario::RereadFails {
        let reason = "result unavailable".to_owned();
        ledger.record_outcome(unread(RoleRecordKind::Infra {
            reason,
            unreadable: false,
        }));
    }
    gate_of(&ledger)
}

fn role_record(agent: &str, verdict: RoleVerdict) -> RoleReviewRecord {
    assert!(verdict.coverage_error.is_none(), "{verdict:?}");
    RoleReviewRecord {
        agent: agent.into(),
        stage_run: "stg_1".into(),
        role: Some(verdict.role),
        model: format!("{agent}/model"),
        vendor: agent.into(),
        head: Some(verdict.head),
        base: verdict.base,
        kind: RoleRecordKind::Verdict {
            outcome: verdict.outcome,
            findings: verdict.findings,
            resolved_findings: verdict.resolved_findings,
            unresolved_findings: verdict.unresolved_findings,
            scope_paths: verdict.scope_paths,
        },
    }
}

fn unread(kind: RoleRecordKind) -> RoleReviewRecord {
    RoleReviewRecord {
        agent: AGENT.into(),
        stage_run: "stg_1".into(),
        role: None,
        model: "vendor/model".into(),
        vendor: "vendor".into(),
        head: None,
        base: None,
        kind,
    }
}

/// The gate's decision on `ledger` at [`H`]: ships on a pass, an outage when only outages
/// (or outages after an acceptance) stand, else refused.
fn gate_of(ledger: &ReviewBudgetLedger) -> Gate {
    if ledger
        .records
        .last()
        .is_some_and(|record| record.kind.is_unreadable())
    {
        return Gate::Refused;
    }
    let check = SelectionCheck {
        level: ReviewLevel::Standard,
        touches_code: true,
        multiple_vendors_available: true,
    };
    let order = |commit: &str| [B, H].iter().position(|at| *at == commit);
    let ancestor =
        |a: &str, b: &str| Ok(matches!((order(a), order(b)), (Some(a), Some(b)) if a <= b));
    let changed = |_: &str, _: &str| Ok(vec!["src/lib.rs".to_owned()]);
    let eval = evaluate_role_rounds(ledger, H, check, &[B.to_owned()], ancestor, changed).unwrap();
    if eval.passed {
        Gate::Ships
    } else if eval.infra_only || ledger.accepted_then_infra().is_some() {
        Gate::Outage
    } else {
        Gate::Refused
    }
}

#[tokio::test]
async fn the_gate_is_never_more_permissive_than_base() {
    let corpus: Vec<Case> = [
        normal_path(),
        blocking_records(),
        blocking_json_layouts(),
        review_findings(),
        review_five(),
        final_findings(),
        cut_findings(),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut wrong = Vec::new();
    for case in &corpus {
        let gate = decide(case).await;
        if gate > case.base {
            wrong.push(format!(
                "{}: {gate:?}, more permissive than base {:?}",
                case.name, case.base
            ));
        } else if let Some(expected) = case.expected {
            if gate != expected {
                wrong.push(format!("{}: {gate:?}, expected {expected:?}", case.name));
            }
        } else if gate != case.base
            && !matches!(
                (case.reader, case.base, gate),
                (Reader::Role, Gate::Outage, Gate::Refused)
            )
        {
            wrong.push(format!(
                "{}: {gate:?}, where base read {:?}",
                case.name, case.base
            ));
        }
    }
    assert!(corpus.len() > 60, "the corpus holds every probe row");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
