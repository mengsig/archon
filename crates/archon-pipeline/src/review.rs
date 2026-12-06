//! The review a pipeline declares one of its stages holds (ARCHITECTURE §8.2): what its
//! agent must put on record, what Archon checked of it, and the line later stages get.

mod delta;
mod resolved;

pub use delta::DeltaHistory;

use std::collections::{BTreeMap, BTreeSet};

use archon_core::run::{
    BlockerMentions, LineKind, Verdict as Said, is_review_finding_id, markdown_lines, strip_label,
    summary_json, wrapped_summary,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::record::{RecordError, Refusal, Remedy};
use crate::spec::ReviewDuty;

/// Most reviewers one record may name: more is a lead listing its tree.
pub const MAX_NAMED_REVIEWERS: usize = 12;

/// `review` keys only Archon writes: the reviewers it found, or why it found too few.
const REVIEWER_AGENTS: &str = "reviewer_agents";
const REVIEWER_MODELS: &str = "reviewer_models";
/// Earlier reviewers the lead did not name that Archon found anchoring named delta reads.
const IMPLICIT_REVIEWER_AGENTS: &str = "implicit_reviewer_agents";
const UNVERIFIED: &str = archon_core::run::REVIEW_REFUSED_KEY;
/// Set beside [`UNVERIFIED`] when rewriting the record alone answers the refusal.
const REWRITABLE: &str = "unverified_rewritable";
const MISSING_REVIEW: &str = "unverified_missing_review";
/// Set beside [`UNVERIFIED`] when one review of the whole change at the final head answers it.
const FINAL_REVIEW: &str = "unverified_final_review";
/// What Archon wrote for the one reviewer before a review could need several,
/// beside the model its lead named.
const LEGACY_REVIEWER_AGENT: &str = "reviewer_agent";
const LEGACY_REVIEWER_MODEL: &str = "reviewer_model";
/// What each reviewer Archon read returned: verdict, head, base and finding count.
const REVIEWER_VERDICTS: &str = "reviewer_verdicts";
/// Reviewer ids the lead named that Archon corrected to the agents it delegated to.
const REVIEWER_CORRECTIONS: &str = "reviewer_id_corrections";
/// The branch head the counted passes were held to.
const REVIEWED_HEAD: &str = "reviewed_head";
/// Where the whole pull request a review item passed started, from GitHub's base.
const REVIEWED_FORK: &str = "reviewed_fork";
/// Why Archon delivered committed work whose review did not end in a pass.
const INCOMPLETE_REASON: &str = "incomplete_reason";
/// Open blocking findings recorded beside an incomplete review delivery.
const OPEN_BLOCKERS: &str = "open_blockers";
const ARCHON_KEYS: [&str; 15] = [
    REVIEWED_HEAD,
    REVIEWED_FORK,
    REVIEWER_AGENTS,
    REVIEWER_MODELS,
    REVIEWER_VERDICTS,
    REVIEWER_CORRECTIONS,
    IMPLICIT_REVIEWER_AGENTS,
    INCOMPLETE_REASON,
    OPEN_BLOCKERS,
    UNVERIFIED,
    REWRITABLE,
    MISSING_REVIEW,
    FINAL_REVIEW,
    LEGACY_REVIEWER_AGENT,
    LEGACY_REVIEWER_MODEL,
];

/// A reviewer's request to bring in one additional reviewer (hard cap: 2 total).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscalationRequest {
    pub model: String,
    pub focus: String,
    pub reason: String,
}

/// One reviewer of a passed review: an agent Archon found among those the
/// stage delegated to, and the model Aether ran it on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reviewer {
    pub model: String,
    pub agent: String,
}

/// A reviewer's own verdict, from the JSON result of its task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub pass: bool,
    /// The commit it read the change at.
    pub head: String,
    /// Where the diff it read starts; `None` for the whole change.
    pub base: Option<String>,
    /// Whether the saved read proves its scope. False only for legacy failures.
    pub scope_known: bool,
    /// How many findings it listed; `None` when its result gave no list.
    pub findings: Option<usize>,
    /// How many of those are blocking, not follow-ups marked `"blocking": false`.
    pub blocking: Option<usize>,
    /// Each blocking finding as one line: what, where and the remedy given.
    pub blocking_findings: Vec<String>,
    pub listed_findings: Vec<ReviewFinding>,
    pub resolved_findings: Vec<String>,
    /// IDs explicitly held open. None when no authoritative dispositions are available.
    pub open_findings: Option<Vec<String>>,
    /// Optional request to escalate to one additional reviewer.
    pub escalate: Option<EscalationRequest>,
}

/// The delivery gate's decision for each blocking finding it could judge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockerDecisions {
    pub open: Vec<OpenBlocker>,
    pub resolved: BTreeMap<String, BlockerResolution>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenBlocker {
    pub id: String,
    pub agent: String,
    pub head: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockerResolution {
    pub agent: String,
    pub inferred: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

/// A listed finding, optionally referring to an ID from an earlier review.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReviewFinding {
    pub description: String,
    pub blocking: bool,
    pub id: Option<String>,
    /// Stable ID assigned by the daemon while replaying its own review journal.
    #[serde(skip)]
    pub recorded_id: Option<String>,
    /// Repository-relative path the review identified as affected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The reviewer's `category`, lowercased; [`TEST_GAP`] marks a missing or weak test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// It gave a [`CITATION`] of its own: a re-listing without one keeps the recorded one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cited: bool,
}

/// The `category` of a finding that is a missing or weak test, not a defect.
pub const TEST_GAP: &str = "test-gap";

impl ReviewFinding {
    /// Read finding metadata from a standalone review, even if it named no commit.
    pub fn listed(structured: &Value) -> Option<Vec<Self>> {
        Some(
            structured
                .get("findings")?
                .as_array()?
                .iter()
                .map(Self::from_value)
                .collect(),
        )
    }

    /// The finding IDs a `resolved_findings` list confirms fixed: each an ID string, or
    /// an object with that `id` and no `status` but `"resolved"`, and none of the `listed`.
    pub fn resolved(value: Option<&Value>, listed: &[Self]) -> Vec<String> {
        resolved::confirmed(value, listed)
    }

    /// Finding IDs explicitly held open in a `resolved_findings` list.
    pub fn held_open(value: Option<&Value>) -> Vec<String> {
        resolved::dispositions(value, &[]).1
    }

    fn from_value(value: &Value) -> Self {
        let described = describe(value).unwrap_or_else(|| one_line(&value.to_string()));
        // The text it rests on travels with it, so every handoff carries what it cites.
        let proof = probe_line(value.get(PROBE)).or_else(|| inspection_line(value));
        let grounds = [grounds(value), proof];
        let grounds: Vec<String> = grounds.into_iter().flatten().collect();
        let description = match grounds.is_empty() {
            true => described,
            false => format!("{described} ({})", grounds.join("; ")),
        };
        let path = ["path", "file"]
            .into_iter()
            .filter_map(|key| value.get(key).and_then(Value::as_str))
            .map(str::trim)
            .map(|path| path.strip_prefix("./").unwrap_or(path))
            .find(|path| !path.is_empty());
        debug_assert!(!description.is_empty() && !description.contains('\n'));
        let finding = Self {
            description,
            blocking: !Said::is_advisory(value),
            id: value.get("id").and_then(finding_id).map(str::to_owned),
            recorded_id: None,
            path: path.map(str::to_owned),
            category: value
                .get("category")
                .and_then(Value::as_str)
                .map(|c| c.trim().to_ascii_lowercase())
                .filter(|c| !c.is_empty()),
            cited: grounded(value.get(CITATION)),
        };
        debug_assert!(
            value
                .get("blocking")
                .and_then(Value::as_bool)
                .is_none_or(|mark| mark == finding.blocking),
            "an explicit blocking mark takes priority"
        );
        finding
    }
}

/// What a reviewer must do when its result gives no verdict Archon can read.
const VERDICT_HOWTO: &str = "give a JSON verdict with `verdict`, `head`, `base`, and `findings`, \
or give `VERDICT: PASS` or `VERDICT: FAIL` beside `head: <commit>` and `base: <commit>`";

/// The review rounds before a reviewer's read: whether it was delegated after
/// a fail was read (or an earlier attempt handed findings on), and the heads
/// that reviewers created before it failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PriorRounds {
    /// A persistent reviewer determines impact and supplies evidence where available.
    pub persistent: bool,
    pub after_a_fail: bool,
    pub failed_heads: BTreeSet<String>,
    /// The IDs recorded blocking before it: one a re-review upholds needs no new probe.
    pub blockers: BTreeSet<String>,
    /// Its lead's contract was issued before blockers needed a probe, so none is
    /// demoted for want of one: the rule the lead was issued holds (A10).
    pub issued_before_probes: bool,
    /// The lead's issued whole-change order also accepts a precise code citation.
    pub admits_inspection: bool,
    /// The probe recorded for each of `blockers` that has one: a re-listing that gives
    /// none of its own keeps it, so the lead's next handoff can still rerun it.
    pub probes: BTreeMap<String, Value>,
    /// Reviewed commits before this read, only under a contract with a separate fix order.
    pub delta: Option<DeltaHistory>,
}

impl PriorRounds {
    /// Whether a read of `head` comes after an earlier round: it was delegated
    /// after a fail was read, or a fail read another head. Parallel reads are one round.
    pub fn precede(&self, head: &str) -> bool {
        assert!(!head.is_empty(), "a verdict names its head");
        let other =
            |failed: &String| !failed.starts_with(head) && !head.starts_with(failed.as_str());
        let later = self.after_a_fail || self.failed_heads.iter().any(other);
        assert!(
            self.failed_heads.iter().all(|h| !h.is_empty()),
            "each fail names its head"
        );
        later
    }
}

impl Verdict {
    /// Prefer the task's `structured` field when it states a verdict. Aether can
    /// auto-complete a Codex review with its final text in `summary` and no
    /// structured verdict: the verdict as JSON (bare, wrapped as the
    /// `complete_task` arguments `{summary, structured}`, or in one fenced
    /// block), or a `VERDICT: PASS|FAIL` line beside `head:` and `base:` lines.
    /// Prose with none of these is never read as a verdict.
    /// A pass counts only when nothing else in the result disputes it; a
    /// fail always fails, even when some of its findings are reclassified.
    /// `earlier` holds the finding IDs Archon recorded, as blocking, for other reviewers.
    /// It reads a first round, where only answering an `earlier` ID makes a re-review.
    pub fn read_result(
        summary: &str,
        structured: Option<&Value>,
        earlier: &BTreeSet<String>,
    ) -> Result<Self, String> {
        let rounds = PriorRounds {
            blockers: earlier.clone(),
            ..PriorRounds::default()
        };
        Self::read_result_settling(summary, structured, (earlier, &rounds), &BTreeSet::new())
    }

    /// [`Self::read_result`] for a reviewer after the review `rounds`, before whom the
    /// blocking findings `open` were open. Its prose's blocker mentions (`The blocker was
    /// fixed`) dispute no pass when its `structured` verdict settles every one.
    pub fn read_result_settling(
        summary: &str,
        structured: Option<&Value>,
        (earlier, rounds): (&BTreeSet<String>, &PriorRounds),
        open: &BTreeSet<String>,
    ) -> Result<Self, String> {
        if let Some(reason) = unable_to_run(summary, structured) {
            return Err(format!("{UNABLE_REFUSAL}: {reason}"));
        }
        let (claims, _) = archon_core::run::review_claims(summary);
        if structured.into_iter().chain(&claims).any(|record| {
            record
                .get("findings")
                .is_some_and(|list| !list.is_null() && !list.is_array())
        }) {
            return Err("its findings must be a JSON array".into());
        }
        if let Some(read) = delta::read(summary, structured, rounds, open) {
            return read;
        }
        let Classified {
            later,
            unproven,
            unproven_stated,
            structured: reclassified,
            json: reclassified_json,
        } = Classified::of(summary, structured, (earlier, rounds));
        let follow_up = |finding: &Value| {
            (later && is_new_test_gap(finding)) || unproven_stated.contains(finding)
        };
        let read = Self::read_stated(summary, reclassified.as_ref(), reclassified_json.clone())?;
        if read.pass {
            Self::refuse_disputed_pass(summary, reclassified.as_ref(), &follow_up, open)?;
            return Ok(read);
        }
        let stated = [reclassified.as_ref(), reclassified_json.as_ref()];
        if !rounds.persistent {
            Self::refuse_ungrounded(stated, later, earlier)?;
        }
        // Structured findings left no blocker, so one only its summary lists needs restating.
        let unread = unproven > 0 || later;
        if unread && read.blocking == Some(0) && summary_blocker(summary, &follow_up) {
            return Err(format!("{SUMMARY_ONLY_BLOCKER}: {VERDICT_HOWTO}"));
        }
        Ok(read.with_summary_findings(summary, &follow_up))
    }

    /// `Err` for a pass something in the result takes back: a blocker in its
    /// `reclassified` data or summary that is no `follow_up`, or its words.
    fn refuse_disputed_pass(
        summary: &str,
        reclassified: Option<&Value>,
        follow_up: &dyn Fn(&Value) -> bool,
        open: &BTreeSet<String>,
    ) -> Result<(), String> {
        let mentions = match reclassified.is_some_and(|data| settles_every(data, open)) {
            true => BlockerMentions::Settled,
            false => BlockerMentions::Dispute,
        };
        assert!(
            mentions == BlockerMentions::Dispute || !open.is_empty(),
            "only open blockers are settled"
        );
        let disputed = Said::pass_disputed_beside(summary, reclassified, follow_up, mentions);
        if disputed {
            return Err(disputed_pass(summary));
        }
        Ok(())
    }

    /// `Err` for a fail's blocker, in the `stated` data, that cites nothing, or for a
    /// `later` read's new blocker that names no failure and answers no `earlier` ID.
    fn refuse_ungrounded(
        stated: [Option<&Value>; 2],
        later: bool,
        earlier: &BTreeSet<String>,
    ) -> Result<(), String> {
        if let Some(finding) = stated.into_iter().flatten().find_map(uncited_blocker) {
            return Err(format!("{UNCITED_BLOCKER_REFUSAL}: {finding}"));
        }
        // After an earlier round, a fail blocks on an open finding or a concrete new failure.
        let mut vague = stated.into_iter().flatten().filter(|_| later);
        if let Some(finding) = vague.find_map(|data| vague_new_blocker(data, earlier)) {
            return Err(format!("{VAGUE_BLOCKER_REFUSAL}: {finding}"));
        }
        Ok(())
    }

    /// Whether a read comes after an earlier review round (`re_review`, or after
    /// `rounds`), and its `structured` and summary `json` as read then: new test gaps follow up.
    fn as_read_after(
        summary: &str,
        (structured, json): (Option<&Value>, Option<Value>),
        (re_review, rounds): (bool, &PriorRounds),
    ) -> (bool, Option<Value>, Option<Value>) {
        if rounds.delta.is_some() {
            return (false, structured.cloned(), json);
        }
        let (mut demoted, mut demoted_json) = (structured.cloned(), json.clone());
        for data in [demoted.as_mut(), demoted_json.as_mut()] {
            data.into_iter().for_each(demote_new_test_gaps);
        }
        // Only the demoted read names the head of a pass beside a blocking new test gap.
        let head = Self::read_stated(summary, demoted.as_ref(), demoted_json.clone());
        let later = re_review || head.is_ok_and(|read| rounds.precede(&read.head));
        assert!(later || !re_review, "a re-review is a later read");
        if later {
            return (true, demoted, demoted_json);
        }
        assert_eq!(
            demoted.is_some(),
            structured.is_some(),
            "demoting keeps the verdict"
        );
        (false, structured.cloned(), json)
    }

    /// This fail with each readable finding its summary's JSON, or a wrapped summary's,
    /// lists and it does not hold yet (by ID or wording) added: a blocker as blocking, a
    /// `follow_up` or advisory one not. The fix hand-off holds every proven blocker stated.
    fn with_summary_findings(mut self, summary: &str, follow_up: &dyn Fn(&Value) -> bool) -> Self {
        assert!(!self.pass, "only a fail hands blockers on");
        let blocker_lines = |listed: &[ReviewFinding]| -> Vec<String> {
            let blockers = listed.iter().filter(|f| f.blocking);
            blockers.map(|f| f.description.clone()).collect()
        };
        assert_eq!(
            self.blocking_findings,
            blocker_lines(&self.listed_findings),
            "each handoff line is a listed blocker's"
        );
        let json = summary_json(summary);
        let inner = wrapped_summary(summary).as_deref().and_then(summary_json);
        let stated: Vec<Value> = [json, inner]
            .into_iter()
            .flatten()
            .filter_map(|data| data.get("findings")?.as_array().cloned())
            .flatten()
            .filter(|finding| describe(finding).is_some())
            .collect();
        for finding in &stated {
            let blocks = !Said::is_advisory(finding) && !follow_up(finding);
            self.hold(ReviewFinding::from_value(finding), blocks);
        }
        self.blocking_findings = blocker_lines(&self.listed_findings);
        let listed = &self.listed_findings;
        // As in a single result, an ID it lists again is open, never resolved.
        let held = |id: &String| listed.iter().any(|f| f.id.as_ref() == Some(id));
        self.resolved_findings.retain(|id| !held(id));
        if !listed.is_empty() {
            self.findings = Some(listed.len());
            self.blocking = Some(listed.iter().filter(|f| f.blocking).count());
        }
        assert_eq!(
            self.blocking.unwrap_or(0),
            self.blocking_findings.len(),
            "one handoff line per blocker"
        );
        assert_eq!(
            self.listed_findings.len(),
            self.findings.unwrap_or(0),
            "one description per listed finding"
        );
        self
    }

    /// List `read` as one finding with the listed ones that are the same: the first with
    /// its ID and the first unnamed one with its wording, or, when `read` names none, the
    /// first with its wording. A listing may repeat an ID or a wording on purpose, so no more.
    /// The one kept is a listed blocker, else `read` when it blocks (its proven wording),
    /// else the first listed, and it takes any ID given: one finding, handed on once.
    fn hold(&mut self, mut read: ReviewFinding, blocks: bool) {
        read.blocking = blocks;
        let named = read.id.is_some();
        let same = |held: &ReviewFinding| match (&held.id, &read.id) {
            (Some(listed), Some(stated)) => listed == stated,
            _ => held.description == read.description,
        };
        let Some(at) = self.listed_findings.iter().position(&same) else {
            self.listed_findings.push(read);
            return;
        };
        let before = self.listed_findings.len();
        let (mut matched, mut kept) = (Vec::new(), Vec::new());
        let (mut by_id, mut by_wording) = (false, false);
        for held in std::mem::take(&mut self.listed_findings) {
            let taken = match named && held.id.is_some() {
                true => &mut by_id,
                false => &mut by_wording,
            };
            if same(&held) && !*taken {
                *taken = true;
                matched.push(held);
            } else {
                kept.push(held);
            }
        }
        let gathered = matched.len();
        let id = read
            .id
            .clone()
            .or_else(|| matched.iter().find_map(|held| held.id.clone()));
        let mut merged = match matched.iter().position(|held| held.blocking) {
            Some(blocker) => matched.swap_remove(blocker),
            None if blocks => read,
            None => matched.swap_remove(0),
        };
        merged.id = id;
        assert!(
            merged.blocking || !blocks,
            "a stated blocker is held blocking"
        );
        // Every entry before the first match stays, so the merged one keeps its place.
        kept.insert(at, merged);
        self.listed_findings = kept;
        assert!((1..=2).contains(&gathered), "one by ID, one by wording");
        assert_eq!(self.listed_findings.len() + gathered - 1, before);
    }

    /// The verdict the result states, from the first form it gives one in.
    /// `json` is the summary's JSON, its findings reclassified as `structured`'s are.
    fn read_stated(
        summary: &str,
        structured: Option<&Value>,
        json: Option<Value>,
    ) -> Result<Self, String> {
        if structured.is_some_and(|data| Said::from_structured(data).is_some()) {
            let mut read = Self::read(structured)?;
            read.claims_agree(summary, structured)?;
            return Ok(read);
        }
        // JSON that states no verdict (a test report) is evidence; the lines decide.
        if let Some(data) = json.clone().filter(|data| Said::as_worded(data).is_some()) {
            let mut read = Self::read(Some(&Self::json_fields(data, summary, structured)))?;
            read.claims_agree(summary, structured)?;
            return match Said::from_summary(summary) {
                None => Ok(read),
                Some(Said::Pass) if read.pass => Ok(read),
                Some(Said::Fail) if !read.pass => Ok(read),
                Some(Said::Unknown) => Err(no_verdict(summary, None)),
                Some(_) => Err(format!(
                    "its summary's JSON verdict and its final `VERDICT:` line disagree: {VERDICT_HOWTO}"
                )),
            };
        }
        match Said::from_summary(summary) {
            Some(verdict @ (Said::Pass | Said::Fail)) => {
                Self::from_lines(summary, structured, json.as_ref(), verdict == Said::Pass)
            }
            None if json.is_some() => Err(format!(
                "its summary's JSON carries no `verdict`: {VERDICT_HOWTO}"
            )),
            Some(Said::Unknown) | None => Err(no_verdict(summary, structured)),
        }
    }

    /// A verdict given as JSON in the summary. A commit or findings list it
    /// leaves out or null comes from a `structured` that gave no verdict, then
    /// a commit from the summary's `head:`/`base:` lines, as a `VERDICT:` line's would.
    fn json_fields(mut given: Value, summary: &str, structured: Option<&Value>) -> Value {
        let fields = given.as_object_mut().expect("a JSON verdict is an object");
        let extra = structured.and_then(Value::as_object);
        assert!(
            extra.is_none_or(|extra| !extra.contains_key("verdict")),
            "a structured verdict is read first"
        );
        let stated = |value: Option<&Value>| value.filter(|value| !value.is_null()).cloned();
        for key in ["head", "base", "findings", "resolved_findings", "escalate"] {
            if stated(fields.get(key)).is_some() {
                continue;
            }
            let line = || match key {
                "head" | "base" => labelled(summary, key).map(Value::from),
                _ => None,
            };
            if let Some(value) = stated(extra.and_then(|extra| extra.get(key))).or_else(line) {
                fields.insert(key.to_owned(), value);
            }
        }
        given
    }

    /// A verdict given as a `VERDICT:` line: the commit it read comes from
    /// `head:`/`base:` lines, else from a `structured` that gave no verdict;
    /// a line and a structured field naming different commits are refused.
    fn from_lines(
        summary: &str,
        structured: Option<&Value>,
        json: Option<&Value>,
        pass: bool,
    ) -> Result<Self, String> {
        let field = |key| {
            [structured, json]
                .into_iter()
                .flatten()
                .find_map(|data| data.get(key).filter(|value| !value.is_null()))
        };
        let line = |label| labelled(summary, label).map(Value::from);
        let Some(head) = commit_of(line("head").as_ref().or(field("head"))) else {
            return Err(format!(
                "its summary has a `VERDICT:` line but no `head: <commit>` line naming the commit it read: {VERDICT_HOWTO}"
            ));
        };
        let base = match line("base").as_ref().or(field("base")) {
            None | Some(Value::Null) => None,
            given => Some(commit_of(given).ok_or("its `base:` line names no commit")?),
        };
        let listed = field("findings").and_then(Value::as_array);
        validate_findings(listed)?;
        let escalate = escalation_of(field("escalate"))?;
        let mut read = Self::judged(
            pass,
            head,
            base,
            listed,
            field("resolved_findings"),
            escalate,
        )?;
        read.claims_agree(summary, structured)?;
        Ok(read)
    }

    /// `Err` when any top-level `head:`/`base:` line of the summary, its JSON
    /// or `structured` names another commit than this verdict read.
    fn claims_agree(&mut self, summary: &str, structured: Option<&Value>) -> Result<(), String> {
        let (mut claims, wrappers) = archon_core::run::review_claims(summary);
        claims.extend(summary_json(summary));
        let mut head = Some(self.head.clone());
        for (label, agreed) in [("head", &mut head), ("base", &mut self.base)] {
            for text in std::iter::once(summary).chain(wrappers.iter().map(String::as_str)) {
                for line in labelled_lines(text, label) {
                    agree_commit(label, agreed, Some(&Value::from(line)), "summary line")?;
                }
            }
            agree_commit(
                label,
                agreed,
                structured.and_then(|data| data.get(label)),
                "structured field",
            )?;
            for claim in &claims {
                agree_commit(label, agreed, claim.get(label), "summary JSON")?;
            }
        }
        self.head = head.expect("the selected verdict names its head");
        Ok(())
    }

    /// Read a reviewer's `{"verdict", "head", "base"}`; `Err` says, in words
    /// for the operator, what keeps it from being a verdict on a commit.
    pub fn read(structured: Option<&Value>) -> Result<Self, String> {
        let Some((value, data)) = structured.and_then(|v| Some((v, v.as_object()?))) else {
            return Err(format!(
                "its result carries no structured verdict: {VERDICT_HOWTO}"
            ));
        };
        validate_findings(data.get("findings").and_then(Value::as_array))?;
        let pass = match Said::from_structured(value) {
            Some(Said::Pass) => true,
            Some(Said::Fail) => false,
            Some(Said::Unknown) if Said::as_worded(value) == Some(Said::Pass) => {
                assert!(
                    Said::lists_blocking(value),
                    "only its findings unread a pass"
                );
                return Err("its verdict passes but lists a blocking finding".to_owned());
            }
            Some(Said::Unknown) => {
                let said = Said::stated("", structured).unwrap_or_default();
                return Err(format!(
                    "its `verdict` is {:?}, not \"pass\" or \"fail\"",
                    one_line(&said)
                ));
            }
            None => {
                return Err(format!("its result carries no `verdict`: {VERDICT_HOWTO}"));
            }
        };
        let head = commit_of(data.get("head")).ok_or("its `head` names no commit it read")?;
        let base = match data.get("base") {
            None | Some(Value::Null) => None,
            given => Some(commit_of(given).ok_or("its `base` names no commit")?),
        };
        assert!(head.len() >= MIN_COMMIT_CHARS, "a checked commit id");
        let listed = data.get("findings").and_then(Value::as_array);
        let escalate = escalation_of(data.get("escalate"))?;
        Self::judged(
            pass,
            head,
            base,
            listed,
            data.get("resolved_findings"),
            escalate,
        )
    }

    /// The verdict a reviewer stated, `pass` or not, with the findings it `listed`.
    fn judged(
        pass: bool,
        head: String,
        base: Option<String>,
        listed: Option<&Vec<Value>>,
        resolved: Option<&Value>,
        escalate: Option<EscalationRequest>,
    ) -> Result<Self, String> {
        let listed_findings: Vec<_> = listed
            .into_iter()
            .flatten()
            .map(ReviewFinding::from_value)
            .collect();
        let blocking_findings: Vec<_> = listed_findings
            .iter()
            .filter(|f| f.blocking)
            .map(|f| f.description.clone())
            .collect();
        if pass && !blocking_findings.is_empty() {
            return Err("its verdict passes but lists a blocking finding".to_owned());
        }
        let (resolved_findings, open_findings) = resolved::dispositions(resolved, &listed_findings);
        let read = Self {
            pass,
            head,
            base,
            scope_known: true,
            findings: listed.map(Vec::len),
            blocking: listed.map(|_| blocking_findings.len()),
            blocking_findings,
            listed_findings,
            resolved_findings,
            open_findings: Some(open_findings),
            escalate,
        };
        assert!(
            read.blocking <= read.findings,
            "blocking findings are among those listed"
        );
        assert_eq!(
            read.listed_findings.len(),
            read.findings.unwrap_or(0),
            "one description per listed finding"
        );
        Ok(read)
    }
}

/// Why a reviewer's `structured` `resolved_findings` confirms less than it lists,
/// so the reviewer can correct it; `None` when every entry confirms a finding ID.
pub fn unread_resolutions(structured: &Value) -> Option<String> {
    resolved::unread(structured)
}

/// Whether a reviewer's `structured` result could settle blockers at all: it claims a
/// pass and each finding it lists is [advisory](Said::is_advisory).
pub fn could_settle(structured: &Value) -> bool {
    let passes = Said::as_worded(structured) == Some(Said::Pass);
    let findings = match structured.get("findings") {
        None | Some(Value::Null) => Some(&[][..]),
        Some(listed) => listed.as_array().map(Vec::as_slice),
    };
    let follow_ups = findings.is_some_and(|listed| listed.iter().all(Said::is_advisory));
    let could = passes && follow_ups;
    assert!(
        !could || !Said::lists_blocking(structured),
        "a verdict that could settle blockers lists none"
    );
    could
}

/// What precedes a reviewer's read: the finding IDs Archon recorded for other reviewers,
/// which a re-review answers, and the review rounds before it.
pub type Before<'a> = (&'a BTreeSet<String>, &'a PriorRounds);

/// A result's findings as the gate classifies them before it reads the verdict: blockers
/// lacking a citation or supporting evidence follow up first (unless issued before probes), then, on a
/// read after an earlier round, new test gaps. The live precheck reads the same.
struct Classified {
    /// The read comes after an earlier review round: it re-reviews, or the rounds precede it.
    later: bool,
    /// How many blockers follow up for want of a citation or supporting evidence.
    unproven: usize,
    /// Those blockers as stated: the bare summary is read again, where only its value
    /// tells a finding apart.
    unproven_stated: Vec<Value>,
    structured: Option<Value>,
    /// The summary's JSON, its findings classified as `structured`'s are.
    json: Option<Value>,
}

impl Classified {
    fn of(summary: &str, structured: Option<&Value>, (earlier, rounds): Before<'_>) -> Self {
        let json = summary_json(summary);
        if rounds.persistent {
            return Self {
                later: false,
                unproven: 0,
                unproven_stated: Vec::new(),
                structured: structured.cloned(),
                json,
            };
        }
        let inner = wrapped_summary(summary).as_deref().and_then(summary_json);
        let stated = [structured, json.as_ref(), inner.as_ref()];
        let answers = |data: &Value| answers_earlier(data, earlier);
        let re_review = stated.into_iter().flatten().any(answers);
        let unproven_stated = match rounds.issued_before_probes {
            true => Vec::new(),
            false => unproven_wherever_listed(stated, rounds),
        };
        // Unproven blockers follow up first, so no other check reads them as blocking.
        let (mut proven, mut proven_json, unproven) = match rounds.issued_before_probes {
            true => (structured.cloned(), json, 0),
            false => without_unproven((structured.cloned(), json), rounds),
        };
        for data in [proven.as_mut(), proven_json.as_mut()]
            .into_iter()
            .flatten()
        {
            keep_recorded_probes(data, &rounds.probes);
        }
        let (later, read, read_json) =
            Verdict::as_read_after(summary, (proven.as_ref(), proven_json), (re_review, rounds));
        assert_eq!(
            read.is_some(),
            structured.is_some(),
            "classifying keeps a result given"
        );
        assert_eq!(
            read.as_ref().and_then(|read| read.get("verdict")),
            structured.and_then(|given| given.get("verdict")),
            "classifying keeps the verdict"
        );
        Self {
            later,
            unproven,
            unproven_stated,
            structured: read,
            json: read_json,
        }
    }
}

/// A reviewer explicitly claimed a pass in `structured` and listed a finding that is not
/// [advisory](Said::is_advisory) once the gate classifies its result (`Classified`), read
/// `before` as the gate reads it: an unsupported blocker and a later round's new test
/// gap are follow-ups.
pub fn pass_with_open_blockers(summary: &str, structured: &Value, before: Before<'_>) -> bool {
    if delta::read(summary, Some(structured), before.1, &BTreeSet::new()).is_some() {
        return false;
    }
    let read = Classified::of(summary, Some(structured), before).structured;
    let read = read.as_ref().expect("a given result stays given");
    Said::as_worded(read) == Some(Said::Pass)
        && read
            .get("findings")
            .and_then(Value::as_array)
            .is_some_and(|findings| findings.iter().any(|f| !Said::is_advisory(f)))
}

/// [`could_settle`] for `structured` as the gate classifies it (`Classified`) `before`.
pub fn could_settle_as_read(summary: &str, structured: &Value, before: Before<'_>) -> bool {
    let read = Classified::of(summary, Some(structured), before).structured;
    let read = read.as_ref().expect("a given result stays given");
    assert!(
        !could_settle(structured) || could_settle(read),
        "classifying only adds follow-ups"
    );
    could_settle(read)
}

/// Whether a reviewer's `structured` result settles every `open` blocking finding: it
/// [could settle](could_settle) and its `resolved_findings` names each. None open, none settled.
fn settles_every(structured: &Value, open: &BTreeSet<String>) -> bool {
    if open.is_empty() || !could_settle(structured) {
        return false;
    }
    let listed = ReviewFinding::listed(structured).unwrap_or_default();
    let resolved: BTreeSet<String> =
        ReviewFinding::resolved(structured.get("resolved_findings"), &listed)
            .into_iter()
            .collect();
    open.is_subset(&resolved)
}

/// Whether `data` resolves or lists any ID Archon recorded `earlier`: only
/// that makes a re-review, never an ID the reviewer made up or gave itself.
fn answers_earlier(data: &Value, earlier: &BTreeSet<String>) -> bool {
    let resolved = ReviewFinding::resolved(data.get("resolved_findings"), &[]);
    let listed = data.get("findings").and_then(Value::as_array);
    let listed_ids = listed
        .into_iter()
        .flatten()
        .filter_map(|f| f.get("id").and_then(finding_id));
    let mut ids = resolved.iter().map(String::as_str).chain(listed_ids);
    ids.any(|id| earlier.contains(id))
}

/// The `verdict` of a reviewer whose tools could not run, so it read nothing.
pub const UNABLE: &str = "unable";

/// Opens the refusal of a reviewer that could not run: no verdict, and so no round.
pub const UNABLE_REFUSAL: &str =
    "it could not run (`\"verdict\": \"unable\"`), so it read nothing and gave no verdict";

/// Opens the refusal of a later round's new blocker that names no failure.
pub const VAGUE_BLOCKER_REFUSAL: &str = "its new blocking finding in a later round names no \
concrete failure: a later round's new blocker gives `failure_scenario` (the input and the \
wrong result or crash), else it is `\"blocking\": false`";

/// The field a later round's new blocking finding states its failure in.
pub const FAILURE_SCENARIO: &str = "failure_scenario";

/// The field a blocking finding quotes the request, or a spec or doc line with its path, in.
pub const CITATION: &str = "citation";

/// The field a defect that needs no spec gives its test name, command output or code line in.
pub const EVIDENCE: &str = "evidence";

/// The field for a rerunnable probe, with `command`, `expected`, and `observed` filled.
pub const PROBE: &str = "probe";

/// Opens the refusal of a blocking finding grounded in neither the request nor evidence.
pub const UNCITED_BLOCKER_REFUSAL: &str = "its blocking finding is malformed, so it does not \
block: a blocking finding gives `citation` (a short verbatim quote of the request, or a spec or \
doc line with its path) or, for a defect that needs no spec (a crash, failing test, data loss or \
security hole), `evidence` (a test name, command output or code line); restate it with one, or \
mark it `\"blocking\": false`";

/// Why a reviewer could not run, when its result says `"verdict": "unable"` in
/// `structured` or else its summary's JSON: an infrastructure failure, not a verdict.
pub fn unable_to_run(summary: &str, structured: Option<&Value>) -> Option<String> {
    let json = summary_json(summary);
    let stated = [structured, json.as_ref()].into_iter().flatten();
    let data = stated
        .into_iter()
        .find(|data| data.get("verdict").is_some())?;
    let word = data.get("verdict")?.as_str()?.trim();
    if !word.eq_ignore_ascii_case(UNABLE) {
        return None;
    }
    let reason = data.get("reason").and_then(Value::as_str).map(one_line);
    let reason = reason.filter(|r| !r.is_empty());
    let reason = reason.unwrap_or_else(|| "it gave no reason".to_owned());
    assert!(!reason.contains('\n'), "a reason is one line");
    Some(reason)
}

/// The first blocking finding of a later review's `data` that answers no
/// `earlier` ID, is no test gap and states no [`FAILURE_SCENARIO`], described; `None` when
/// there is none, or when another blocker stands, so no stated defect is lost.
fn vague_new_blocker(data: &Value, earlier: &BTreeSet<String>) -> Option<String> {
    let findings = data.get("findings")?.as_array()?;
    let answers = |f: &Value| {
        let id = f.get("id").and_then(finding_id);
        id.is_some_and(|id| earlier.contains(id))
    };
    // A test gap's failure is the missing test, which its category names.
    let names_failure = |f: &Value| states_failure(f) || is_new_test_gap(f);
    let mut blockers = findings.iter().filter(|f| !Said::is_advisory(f));
    if blockers.clone().any(|f| answers(f) || names_failure(f)) {
        return None;
    }
    let vague = blockers.next()?;
    assert!(!answers(vague), "an open earlier finding always blocks");
    assert!(!names_failure(vague), "a stated failure always blocks");
    Some(describe(vague).unwrap_or_else(|| one_line(&vague.to_string())))
}

/// The first blocking finding `data` lists with neither [`CITATION`] nor [`EVIDENCE`],
/// described; `None` when every blocker is grounded. Re-listed IDs cite again.
fn uncited_blocker(data: &Value) -> Option<String> {
    let findings = data.get("findings")?.as_array()?;
    let uncited = findings
        .iter()
        .filter(|f| !Said::is_advisory(f))
        .find(|f| !grounded(f.get(CITATION)) && !grounded(f.get(EVIDENCE)))?;
    assert!(
        ReviewFinding::from_value(uncited).blocking,
        "the gate reads it as blocking"
    );
    let described = describe(uncited).unwrap_or_else(|| one_line(&uncited.to_string()));
    assert!(!described.contains('\n'), "a refusal quotes one line");
    Some(described)
}

/// Whether a [`CITATION`] or [`EVIDENCE`] field holds text.
fn grounded(value: Option<&Value>) -> bool {
    grounding(value).is_some()
}

/// What `finding` rests on as one line, `citation: …` or `evidence: …`; `None` for neither.
fn grounds(finding: &Value) -> Option<String> {
    let (key, text) = [CITATION, EVIDENCE]
        .into_iter()
        .find_map(|key| Some((key, grounding(finding.get(key))?)))?;
    assert!(!text.is_empty(), "only text grounds a finding");
    let line = format!("{key}: {text}");
    assert!(!line.contains('\n'), "a description stays one line");
    Some(line)
}

/// The text of a [`CITATION`] or [`EVIDENCE`] field: a non-empty string, an
/// object whose `quote` or `text` is one (after its `path`), or a non-empty list of entries.
fn grounding(value: Option<&Value>) -> Option<String> {
    if let Some(Value::Array(items)) = value {
        let parts: Vec<String> = items
            .iter()
            .filter_map(|item| grounding(Some(item)))
            .collect();
        return (!parts.is_empty()).then(|| parts.join("; "));
    }
    let (text, path) = match value? {
        Value::String(text) => (text.as_str(), None),
        Value::Object(fields) => {
            let text = ["quote", "text", "output", "command"]
                .into_iter()
                .find_map(|key| fields.get(key).and_then(Value::as_str))?;
            (text, fields.get("path").and_then(Value::as_str))
        }
        _ => return None,
    };
    let text = one_line(text);
    if text.is_empty() {
        return None;
    }
    let path = path.map(one_line).filter(|path| !path.is_empty());
    Some(path.map_or_else(|| text.clone(), |path| format!("{path}: {text}")))
}

/// Parse a reviewer's optional `escalate` request (`{model, focus, reason}`).
fn escalation_of(value: Option<&Value>) -> Result<Option<EscalationRequest>, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(fields) = value.as_object() else {
        return Err("its `escalate` must be an object {\"model\", \"focus\", \"reason\"}".into());
    };
    let model = one_line(fields.get("model").and_then(Value::as_str).unwrap_or(""));
    let reason = one_line(fields.get("reason").and_then(Value::as_str).unwrap_or(""));
    let focus = one_line(fields.get("focus").and_then(Value::as_str).unwrap_or(""));
    if model.is_empty() || reason.is_empty() || focus.is_empty() {
        return Err("its `escalate` must give non-empty `model`, `focus` and `reason`".into());
    }
    Ok(Some(EscalationRequest {
        model,
        focus,
        reason,
    }))
}

/// Whether `finding` states a concrete [`FAILURE_SCENARIO`].
fn states_failure(finding: &Value) -> bool {
    let scenario = finding.get(FAILURE_SCENARIO).and_then(Value::as_str);
    scenario.is_some_and(|text| !text.trim().is_empty())
}

/// Whether `finding` is a blocking test gap that names no earlier ID and no
/// concrete failure: one that states a failure is a defect, whatever its category.
fn is_new_test_gap(finding: &Value) -> bool {
    let category = finding.get("category").and_then(Value::as_str);
    let test_gap = category.is_some_and(|c| c.trim().eq_ignore_ascii_case(TEST_GAP));
    let new = finding.get("id").and_then(finding_id).is_none();
    test_gap && new && Said::blocks(finding) && !states_failure(finding)
}

/// Whether a readable blocker lacks its requirement or the evidence its order accepts.
fn lacks_proof(finding: &Value, admits_inspection: bool) -> bool {
    let readable = (finding.is_object() || finding.is_string()) && describe(finding).is_some();
    let evidence =
        probed(finding.get(PROBE)) || (admits_inspection && inspection(finding).is_some());
    let evidenced_list = admits_inspection
        && finding
            .get(EVIDENCE)
            .is_some_and(|v| v.is_array() && grounded(Some(v)));
    let proven = (grounded(finding.get(CITATION)) && evidence) || evidenced_list;
    readable && !Said::is_advisory(finding) && !proven
}

fn inspection(finding: &Value) -> Option<&Value> {
    let evidence = finding.get(EVIDENCE)?;
    is_inspection(evidence).then_some(evidence)
}

fn is_inspection(evidence: &Value) -> bool {
    let filled = |key| {
        evidence
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
    };
    evidence
        .get("line")
        .and_then(Value::as_u64)
        .is_some_and(|line| line > 0)
        && filled("path")
        && filled("quote")
}

fn inspection_line(finding: &Value) -> Option<String> {
    let evidence = inspection(finding)?;
    grounded(finding.get(CITATION)).then(|| {
        let code = serde_json::json!({
            "path": evidence["path"],
            "line": evidence["line"],
            "quote": evidence["quote"]
        });
        format!("inspection: {code}")
    })
}

/// For each of `findings`, the ID it is the first of them to give: the listing Archon
/// records as continuing that ID's finding. One that repeats an ID is a new finding.
fn continued_ids(findings: &[Value]) -> Vec<Option<&str>> {
    let mut given = BTreeSet::new();
    let continued: Vec<Option<&str>> = findings
        .iter()
        .map(|finding| {
            let id = finding.get("id").and_then(finding_id)?;
            given.insert(id).then_some(id)
        })
        .collect();
    assert_eq!(continued.len(), findings.len(), "one answer per finding");
    assert_eq!(
        continued.iter().flatten().count(),
        given.len(),
        "each ID is continued once"
    );
    continued
}

/// Which of `findings` follow up for want of proof: each that [`lacks_proof`], but the one
/// continuing an ID recorded blocking in an earlier round (`upheld`), which needs no new probe.
fn unproven_blockers(findings: &[Value], rounds: &PriorRounds) -> Vec<bool> {
    let continued = continued_ids(findings);
    let unproven: Vec<bool> = findings
        .iter()
        .zip(&continued)
        .map(|(finding, continued)| {
            let reopens = continued.is_some_and(|id| rounds.blockers.contains(id));
            !reopens && lacks_proof(finding, rounds.admits_inspection)
        })
        .collect();
    assert_eq!(unproven.len(), findings.len(), "one answer per finding");
    unproven
}

/// The findings the `stated` lists hold that follow up for want of proof wherever they
/// stand: one that blocks in any place is left out, so the lists block as classified.
fn unproven_wherever_listed(stated: [Option<&Value>; 3], rounds: &PriorRounds) -> Vec<Value> {
    let (mut unproven, mut kept) = (Vec::new(), Vec::new());
    let lists = stated
        .into_iter()
        .flatten()
        .filter_map(|data| data.get("findings")?.as_array());
    for findings in lists {
        for (finding, follows_up) in findings.iter().zip(unproven_blockers(findings, rounds)) {
            match follows_up {
                true => unproven.push(finding.clone()),
                false => kept.push(finding),
            }
        }
    }
    unproven.retain(|finding| !kept.contains(&finding));
    assert!(
        unproven
            .iter()
            .all(|finding| lacks_proof(finding, rounds.admits_inspection)),
        "only a blocker lacking proof follows up"
    );
    unproven
}

/// The probe a recorded finding's `description` carries, as `probe_line` wrote it;
/// `None` when it carries none.
pub fn recorded_probe(description: &str) -> Option<Value> {
    let (_, probe) = probe_at(description.strip_suffix(')')?)?;
    Some(probe)
}

/// Where in a recorded description's `body`, its closing parenthesis cut, the probe
/// `probe_line` wrote starts, and that probe.
fn probe_at(body: &str) -> Option<(usize, Value)> {
    proof_at(body, "probe: ", |probe| probed(Some(probe)))
}

fn inspection_at(body: &str) -> Option<(usize, Value)> {
    proof_at(body, "inspection: ", is_inspection)
}

fn proof_at(body: &str, mark: &str, valid: impl Fn(&Value) -> bool) -> Option<(usize, Value)> {
    // A title may also contain the mark. Only valid evidence at the end counts.
    body.match_indices(mark).find_map(|(at, _)| {
        let proof = serde_json::from_str::<Value>(&body[at + mark.len()..]).ok()?;
        valid(&proof).then_some((at, proof))
    })
}

/// Whether the description preserves a code citation used in place of a probe.
pub fn has_recorded_inspection(description: &str) -> bool {
    description
        .strip_suffix(')')
        .and_then(inspection_at)
        .is_some()
}

/// The [`CITATION`] a recorded finding's `description` carries, as `grounds` wrote it
/// before any probe; `None` when it rests on `evidence` or on nothing. A title quoting
/// the mark may read as one: only the overwrite guard reads it, which then keeps more.
pub fn recorded_citation(description: &str) -> Option<String> {
    const MARK: &str = " (citation: ";
    let body = description.strip_suffix(')')?;
    let grounds = match probe_at(body).or_else(|| inspection_at(body)) {
        Some((at, _)) => body[..at].strip_suffix("; ")?,
        None => body,
    };
    let text = &grounds[grounds.rfind(MARK)? + MARK.len()..];
    assert!(!text.contains('\n'), "a description is one line");
    Some(text.to_owned()).filter(|text| !text.trim().is_empty())
}

/// Give the blocker of `data` that continues each ID its recorded probe in `probes`,
/// when it states no full one of its own: its description then carries a command to rerun.
fn keep_recorded_probes(data: &mut Value, probes: &BTreeMap<String, Value>) {
    let Some(findings) = data.get_mut("findings").and_then(Value::as_array_mut) else {
        return;
    };
    let kept: Vec<Option<&Value>> = continued_ids(findings)
        .into_iter()
        .map(|continued| probes.get(continued?))
        .collect();
    assert_eq!(kept.len(), findings.len(), "one answer per finding");
    for (finding, probe) in findings.iter_mut().zip(kept) {
        let upheld_bare = !Said::is_advisory(finding) && !probed(finding.get(PROBE));
        let Some(probe) = probe.filter(|_| upheld_bare) else {
            continue;
        };
        assert!(probed(Some(probe)), "only a full probe is recorded");
        let fields = finding.as_object_mut().expect("a finding with an ID");
        fields.insert(PROBE.to_owned(), probe.clone());
    }
}

/// A full [`PROBE`] as one line, `probe: {"command": …, "expected": …, "observed": …}`
/// in JSON, so a handoff carries the exact command to rerun; `None` for any other value.
fn probe_line(value: Option<&Value>) -> Option<String> {
    if !probed(value) {
        return None;
    }
    let fields = value?.as_object()?;
    let exact: serde_json::Map<String, Value> = ["command", "expected", "observed"]
        .into_iter()
        .map(|key| (key.to_owned(), fields[key].clone()))
        .collect();
    let line = format!("probe: {}", Value::Object(exact));
    assert!(!line.contains('\n'), "a description stays one line");
    assert!(line.contains("\"command\""), "the probe keeps its command");
    Some(line)
}

/// Whether a [`PROBE`] field is an object whose `command`, `expected` and `observed`
/// all hold text: a command to rerun and what it should and did show.
fn probed(value: Option<&Value>) -> bool {
    let Some(Value::Object(fields)) = value else {
        return false;
    };
    let filled = |key: &str| {
        let text = fields.get(key).and_then(Value::as_str);
        text.is_some_and(|text| !text.trim().is_empty())
    };
    ["command", "expected", "observed"].into_iter().all(filled)
}

/// `structured` and the summary's `json`, each of the [`unproven_blockers`] marked a
/// follow-up, beside the most either had demoted.
fn without_unproven(
    (mut structured, mut json): (Option<Value>, Option<Value>),
    rounds: &PriorRounds,
) -> (Option<Value>, Option<Value>, usize) {
    let demoted = [structured.as_mut(), json.as_mut()]
        .into_iter()
        .flatten()
        .map(|data| demote_unproven_blockers(data, rounds))
        .max()
        .unwrap_or(0);
    (structured, json, demoted)
}

/// Mark each of the [`unproven_blockers`] `data` lists `"blocking": false`; how many it marked.
fn demote_unproven_blockers(data: &mut Value, rounds: &PriorRounds) -> usize {
    let Some(findings) = data.get_mut("findings").and_then(Value::as_array_mut) else {
        return 0;
    };
    let unproven = unproven_blockers(findings, rounds);
    let listed = findings.len();
    let picked = findings
        .iter_mut()
        .zip(&unproven)
        .filter(|(_, picked)| **picked);
    for (finding, _) in picked {
        if let Value::String(text) = finding {
            *finding = serde_json::json!({"description": text.clone()});
        }
        let fields = finding
            .as_object_mut()
            .expect("an unproven blocker is an object or text");
        fields.insert("blocking".into(), Value::Bool(false));
    }
    assert_eq!(findings.len(), listed, "reclassifying drops no finding");
    assert!(
        !unproven_blockers(findings, rounds).contains(&true),
        "no unproven blocker is left"
    );
    unproven.into_iter().filter(|picked| *picked).count()
}

/// Whether the summary's JSON, or a wrapped summary's, lists a finding a fail counts as
/// blocking (marked so, or unmarked and not advisory) that is no `follow_up`.
fn summary_blocker(summary: &str, follow_up: &dyn Fn(&Value) -> bool) -> bool {
    let json = summary_json(summary);
    let inner = wrapped_summary(summary).as_deref().and_then(summary_json);
    let blocks = |finding: &Value| !Said::is_advisory(finding) && !follow_up(finding);
    [json, inner]
        .iter()
        .flatten()
        .filter_map(|data| data.get("findings")?.as_array())
        .any(|findings| findings.iter().any(blocks))
}

/// Mark each new test gap `data` lists `"blocking": false`.
fn demote_new_test_gaps(data: &mut Value) {
    let Some(findings) = data.get_mut("findings").and_then(Value::as_array_mut) else {
        return;
    };
    let listed = findings.len();
    for finding in findings.iter_mut().filter(|f| is_new_test_gap(f)) {
        let fields = finding.as_object_mut().expect("a finding with a category");
        fields.insert("blocking".into(), Value::Bool(false));
    }
    assert_eq!(findings.len(), listed, "reclassifying drops no finding");
    assert!(
        findings.iter().all(|f| !is_new_test_gap(f)),
        "no new test gap is left blocking"
    );
}

fn finding_id(value: &Value) -> Option<&str> {
    value.as_str().filter(|id| is_review_finding_id(id))
}

fn validate_findings(list: Option<&Vec<Value>>) -> Result<(), String> {
    if let Some(finding) = list.into_iter().flatten().find(|f| describe(f).is_none()) {
        return Err(format!(
            "its finding is unreadable: {}",
            one_line(&finding.to_string())
        ));
    }
    Ok(())
}

fn describe(finding: &Value) -> Option<String> {
    let field = |key: &str| {
        let text = finding.get(key).and_then(Value::as_str).map(one_line);
        text.filter(|t| !t.is_empty())
    };
    // Prefer the canonical title, then common reviewer alternatives in this order.
    let what = finding
        .as_str()
        .map(one_line)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            [
                "title",
                "issue",
                "short_summary",
                "summary",
                "description",
                "message",
                "detail",
            ]
            .into_iter()
            .find_map(field)
        });
    let location = ["path", "file", "area"].into_iter().find_map(field);
    let evidence = grounding(finding.get(EVIDENCE));
    let remedy = ["remedy", "recommendation", "fix", "suggestion"]
        .into_iter()
        .find_map(field);
    if what.is_none() && location.is_none() && remedy.is_none() && evidence.is_none() {
        return None;
    }
    let mut line = what
        .or(evidence)
        .unwrap_or_else(|| "an untitled finding".to_owned());
    if let Some(path) = location {
        let at = finding.get("line").and_then(Value::as_u64);
        line += &at.map_or(format!(" at {path}"), |n| format!(" at {path}:{n}"));
    }
    if let Some(remedy) = remedy {
        line += &format!(" (remedy: {remedy})");
    }
    Some(one_line(&line))
}

/// Why a pass is refused when the rest of its result takes it back, quoting
/// the summary's verdict line so the refusal shows what was read.
fn disputed_pass(summary: &str) -> String {
    let read = match Said::stated(summary, None) {
        Some(line) => format!(" (its verdict line reads {:?})", one_line(&line)),
        None => String::new(),
    };
    debug_assert!(!read.contains('\n'), "a quote on one line");
    format!(
        "it passes but its summary's final `VERDICT:` line or JSON verdict does not, \
         text after the JSON verdict opening it takes it back, \
         or it lists a blocking finding{read}: {VERDICT_HOWTO}"
    )
}

/// Why a fail whose `structured` blockers all follow up for want of evidence is refused
/// when its summary's JSON lists one that blocks: the record must hold every blocker.
const SUMMARY_ONLY_BLOCKER: &str = "its structured findings hold no supported blocker, \
but its summary's JSON lists one. List every blocker and its supporting evidence in `structured`";

/// Why a result holds no verdict, quoting the one it gave if any.
fn no_verdict(summary: &str, structured: Option<&Value>) -> String {
    match Said::stated(summary, structured) {
        Some(said) => format!(
            "its verdict {:?} reads as neither pass nor fail: {VERDICT_HOWTO}",
            one_line(&said)
        ),
        None => format!("its result carries no readable verdict: {VERDICT_HOWTO}"),
    }
}

/// The value of the last top-level line of `text` that reads `label: value`;
/// one in a fence, a quote or indented under a list item is an example.
fn labelled(text: &str, label: &str) -> Option<String> {
    labelled_lines(text, label).last().or_else(|| {
        let inner = wrapped_summary(text)?;
        labelled_lines(&inner, label).last()
    })
}

/// The value of every top-level line of `text` that reads `label: value`.
fn labelled_lines<'a>(text: &'a str, label: &'a str) -> impl Iterator<Item = String> + 'a {
    markdown_lines(text)
        .filter(|(kind, _)| *kind == LineKind::Prose)
        .filter_map(move |(_, line)| strip_label(line, label))
        .map(|value| value.trim().trim_matches(['`', '*', '_']).trim().to_owned())
}

/// `Err` when `other`, from `source`, names another commit as `label` than
/// the verdict `read`; an abbreviation of the other counts as the same commit.
fn agree_commit(
    label: &str,
    agreed: &mut Option<String>,
    claim: Option<&Value>,
    source: &str,
) -> Result<(), String> {
    let Some(claim) = claim.filter(|value| !value.is_null()) else {
        return Ok(());
    };
    let other = commit_of(Some(claim))
        .ok_or_else(|| format!("its {source} names an invalid `{label}` commit"))?;
    let Some(read) = agreed.as_ref() else {
        *agreed = Some(other);
        return Ok(());
    };
    debug_assert!(read.len() >= MIN_COMMIT_CHARS && other.len() >= MIN_COMMIT_CHARS);
    if other.starts_with(read.as_str()) {
        *agreed = Some(other);
        return Ok(());
    }
    if read.starts_with(other.as_str()) {
        return Ok(());
    }
    Err(format!(
        "it names two commits as `{label}`: {read} in its verdict and {other} in its {source}"
    ))
}

/// Shortest abbreviated commit id a verdict may give.
const MIN_COMMIT_CHARS: usize = 7;

/// `value` as a commit id: hex, abbreviated to no fewer than seven digits.
/// One trailing `...` or `…` is dropped: models mark abbreviations so, and git still resolves the id.
fn commit_of(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim().trim_matches(['`', '*', '_']).trim();
    let text = text
        .strip_suffix("...")
        .or_else(|| text.strip_suffix('…'))
        .unwrap_or(text);
    let sized = (MIN_COMMIT_CHARS..=64).contains(&text.len());
    let hex = sized && text.bytes().all(|b| b.is_ascii_hexdigit());
    hex.then(|| text.to_ascii_lowercase())
}

/// What a review-holding stage put on record about its change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Evidence {
    /// Reviewers Archon found in Aether passed the change as it stands.
    Passed { reviewers: Vec<Reviewer> },
    /// Committed work delivered even though review did not end in a pass.
    Incomplete {
        reason: String,
        open_blockers: Vec<String>,
    },
    /// No review ran, for the stated reason.
    Skipped { reason: String },
    /// The run's review level is `none`: nothing was asked for.
    NotAsked,
}

impl Evidence {
    /// Read `structured.review` and hold it to `duty`. `Err` says what is
    /// missing or wrong, in words for the agent that wrote it and the operator.
    pub(crate) fn read(structured: Option<&Value>, duty: ReviewDuty) -> Result<Self, RecordError> {
        assert!(
            !duty.may_skip || duty.reviewers == 1,
            "a skip stands in for one reviewer"
        );
        if duty.reviewers == 0 {
            return Ok(Self::NotAsked);
        }
        let needed = duty.reviewers as usize;
        // Refused before its reason is asked for, which no reason would answer.
        if !duty.may_skip && Claim::of(structured) == Some(Claim::Skipped) {
            return Err(skip_refused(needed));
        }
        let evidence = Self::parse(structured)?;
        match &evidence {
            Self::Passed { reviewers } if reviewers.len() < needed => Err(RecordError::new(
                REVIEWERS_FIELD,
                format!(
                    "`review.reviewers`: this run's review level needs {needed} independent \
                     reviewers, and the record names {}",
                    reviewers.len()
                ),
                REVIEW_SHAPE,
            )
            .remedied_by(Remedy::Work)),
            Self::Passed { .. }
            | Self::Incomplete { .. }
            | Self::Skipped { .. }
            | Self::NotAsked => Ok(evidence),
        }
    }

    /// Read `structured.review` whatever the run's review level asked for.
    fn parse(structured: Option<&Value>) -> Result<Self, RecordError> {
        if let Some(incomplete) = incomplete_evidence(structured) {
            return Ok(incomplete);
        }
        let (review, said) = said(structured)?;
        match said {
            Claim::Skipped => Ok(Self::Skipped {
                reason: reason(review)?,
            }),
            Claim::Incomplete => Err(RecordError::new(
                VERDICT_FIELD,
                "`review.verdict`: \"incomplete\" is recorded by Archon only after a review cap \
                 or restate limit is reached. Send the committed fix and open IDs to the reviewer. If it has ended, delegate its replacement within the allowed effort, then name the reviewers that verified the final head",
                REVIEW_SHAPE,
            )
            .remedied_by(Remedy::Work)),
            Claim::Pass => passed(
                review,
                review
                    .get(UNVERIFIED)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim(),
            ),
            Claim::Fail => Err(RecordError::new(
                VERDICT_FIELD,
                format!(
                    "`review.verdict`: the reviewer's verdict is `fail` ({:?})",
                    text(review, "verdict")
                ),
                "`\"pass\"` only once a reviewer passed the fixed change: rewording the \
                 record never changes a verdict",
            )
            .remedied_by(Remedy::Work)),
        }
    }

    /// The review note appended to the stage's summary and PR body, written by
    /// Archon from the structured evidence so later stages need not trust prose.
    pub(crate) fn line(&self) -> String {
        match self {
            Self::Passed { reviewers } => {
                let named: Vec<String> = reviewers
                    .iter()
                    .map(|r| format!("{} (agent {})", r.model, r.agent))
                    .collect();
                format!("REVIEW: pass, by {}", named.join(", "))
            }
            Self::Incomplete {
                reason,
                open_blockers,
            } => {
                let header = format!(
                    "REVIEW: incomplete: {reason}; open blocking findings: {}",
                    open_blockers.len()
                );
                if open_blockers.is_empty() {
                    header
                } else {
                    let list = open_blockers
                        .iter()
                        .map(|finding| format!("- {finding}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    format!("{header}\n{list}")
                }
            }
            Self::Skipped { reason } => format!("REVIEW: skipped: {reason}"),
            Self::NotAsked => "REVIEW: none, as this item's review level asks".to_owned(),
        }
    }
}

/// Archon-recorded incomplete review delivery, if `structured.review` holds one.
fn incomplete_evidence(structured: Option<&Value>) -> Option<Evidence> {
    let review = structured?.get("review")?;
    let reason = text(review, INCOMPLETE_REASON);
    if reason.is_empty() {
        return None;
    }
    let open_blockers = review
        .get(OPEN_BLOCKERS)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(one_line)
        .filter(|line| !line.is_empty())
        .collect();
    Some(Evidence::Incomplete {
        reason,
        open_blockers,
    })
}

const VERDICT_FIELD: &str = "review.verdict";
const REVIEWERS_FIELD: &str = "review.reviewers";
/// What a valid review record looks like.
const REVIEW_SHAPE: &str = "`\"review\": {\"verdict\": \"pass\", \"reviewers\": [\"agt_…\"]}`, \
    with agent IDs from `delegate` or a verified repair list. Include the pass at \
    `git rev-parse HEAD` and the earlier reads it relies on, including failures whose fixes were confirmed";

/// What a review record says of the change, from the strictest to the most lenient.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Claim {
    Fail,
    Incomplete,
    Pass,
    Skipped,
}

impl Claim {
    /// What `structured.review.verdict` says; `None` when it says none of these.
    pub fn of(structured: Option<&Value>) -> Option<Self> {
        said(structured).ok().map(|(_, claim)| claim)
    }
}

/// `structured.review` and what its verdict says.
fn said(structured: Option<&Value>) -> Result<(&Value, Claim), RecordError> {
    let Some(review) = structured.and_then(|s| s.get("review")) else {
        return Err(RecordError::new(
            "review",
            "the result carries no `review` object",
            REVIEW_SHAPE,
        ));
    };
    let verdict = text(review, "verdict");
    let refused = |problem: String| Err(RecordError::new(VERDICT_FIELD, problem, REVIEW_SHAPE));
    if verdict.is_empty() {
        return refused("`review.verdict` is missing".into());
    }
    if verdict.eq_ignore_ascii_case("skipped") {
        return Ok((review, Claim::Skipped));
    }
    if verdict.eq_ignore_ascii_case("incomplete") {
        return Ok((review, Claim::Incomplete));
    }
    match Said::of_phrase(&verdict) {
        Some(Said::Pass) => Ok((review, Claim::Pass)),
        Some(Said::Fail) => Ok((review, Claim::Fail)),
        Some(Said::Unknown) | None => refused(format!(
            "`review.verdict` is {verdict:?}, not \"pass\" or \"skipped\""
        )),
    }
}

fn text(review: &Value, key: &str) -> String {
    one_line(review.get(key).and_then(Value::as_str).unwrap_or(""))
}

fn reason(review: &Value) -> Result<String, RecordError> {
    let reason = text(review, "reason");
    if reason.is_empty() {
        return Err(RecordError::new(
            "review.reason",
            "`review.reason` does not say why no review was needed",
            "one sentence, such as `\"reason\": \"only a comment changed\"`",
        ));
    }
    Ok(reason)
}

fn skip_refused(needed: usize) -> RecordError {
    assert!(needed > 0, "only an owed review is refused");
    RecordError::new(
        VERDICT_FIELD,
        format!(
            "`review.verdict` is \"skipped\", but this run's review level needs {needed} \
             independent reviewer(s) to pass the change"
        ),
        REVIEW_SHAPE,
    )
    .remedied_by(Remedy::Work)
}

/// A pass counts only with the reviewers Archon found and checked. A record
/// stored before 1.1 names its lead's `reviewer_model` beside Archon's agent.
fn passed(review: &Value, unverified: &str) -> Result<Evidence, RecordError> {
    let refused = |why: &str, remedy: Remedy| {
        let named = why.contains(REVIEWERS_FIELD);
        let problem = match named {
            true => why.to_owned(),
            false => format!("`{REVIEWERS_FIELD}`: {why}"),
        };
        Err(RecordError::new(REVIEWERS_FIELD, problem, REVIEW_SHAPE).remedied_by(remedy))
    };
    if !unverified.is_empty() {
        let marked = |key: &str| review.get(key) == Some(&Value::Bool(true));
        let remedy = if marked(REWRITABLE) {
            Remedy::Rewrite
        } else if marked(MISSING_REVIEW) {
            Remedy::MissingReview
        } else if marked(FINAL_REVIEW) {
            Remedy::FinalReview
        } else {
            Remedy::Work
        };
        return refused(unverified, remedy);
    }
    let models = lines_of(review, REVIEWER_MODELS, LEGACY_REVIEWER_MODEL);
    let agents = lines_of(review, REVIEWER_AGENTS, LEGACY_REVIEWER_AGENT);
    if models.is_empty() || agents.len() != models.len() {
        let unchecked = "Archon has not checked its reviewers against Aether";
        return refused(unchecked, Remedy::Work);
    }
    let reviewers = models.into_iter().zip(agents);
    Ok(Evidence::Passed {
        reviewers: reviewers
            .map(|(model, agent)| Reviewer { model, agent })
            .collect(),
    })
}

/// The non-empty lines of the array `review[many]`, else of the string `review[one]`.
fn lines_of(review: &Value, many: &str, one: &str) -> Vec<String> {
    let listed = review.get(many).and_then(Value::as_array);
    let texts: Vec<&str> = match listed {
        Some(entries) => entries.iter().filter_map(Value::as_str).collect(),
        None => review
            .get(one)
            .and_then(Value::as_str)
            .into_iter()
            .collect(),
    };
    let lines = texts.into_iter().map(one_line);
    lines.filter(|line| !line.is_empty()).collect()
}

/// The review a stored result holds, as the line later stages are handed;
/// `None` when it holds none that counts.
pub fn on_record(structured: Option<&Value>) -> Option<String> {
    Evidence::parse(structured).ok().map(|held| held.line())
}

/// The agents a result names in `review.reviewers` for the pass it claims,
/// for Archon to check; `None` unless it claims a pass.
pub fn claimed_reviewers(structured: &Value) -> Option<Vec<String>> {
    let review = structured.get("review")?;
    let verdict = review.get("verdict").and_then(Value::as_str).unwrap_or("");
    if Said::of_phrase(&one_line(verdict)) != Some(Said::Pass) {
        return None;
    }
    let named = review.get("reviewers").and_then(Value::as_array);
    let agents = named.into_iter().flatten().filter_map(Value::as_str);
    let agents = agents.map(one_line).filter(|agent| !agent.is_empty());
    Some(agents.collect())
}

/// Whether `structured` holds a review that names no reviewer: no `review`
/// object, or one that neither fails, is skipped nor lists an agent.
pub(crate) fn names_no_reviewer(structured: &Value) -> bool {
    let Some(review) = structured.get("review") else {
        return true;
    };
    let verdict = one_line(review.get("verdict").and_then(Value::as_str).unwrap_or(""));
    let judged_without = verdict.eq_ignore_ascii_case("skipped")
        || verdict.eq_ignore_ascii_case("incomplete")
        || matches!(Said::of_phrase(&verdict), Some(Said::Fail));
    if judged_without {
        return false;
    }
    let named = review.get("reviewers").and_then(Value::as_array);
    let mut agents = named.into_iter().flatten().filter_map(Value::as_str);
    !agents.any(|agent| !one_line(agent).is_empty())
}

/// Put Archon's finding on a result's review, replacing whatever its agent
/// wrote there: the reviewers it found, or why they do not make the pass.
pub fn record_check(structured: &mut Value, found: Option<Result<Vec<Reviewer>, Refusal>>) {
    let Some(review) = structured.get_mut("review").and_then(Value::as_object_mut) else {
        assert!(found.is_none(), "a checked pass has a review object");
        return;
    };
    for key in ARCHON_KEYS {
        review.remove(key);
    }
    match found {
        Some(Ok(reviewers)) => {
            assert!(!reviewers.is_empty(), "a checked pass has a reviewer");
            let (models, agents): (Vec<String>, Vec<String>) =
                reviewers.into_iter().map(|r| (r.model, r.agent)).unzip();
            review.insert(REVIEWER_MODELS.into(), models.into());
            review.insert(REVIEWER_AGENTS.into(), agents.into());
        }
        Some(Err(refused)) => {
            review.insert(UNVERIFIED.into(), refused.why.into());
            if refused.remedy == Remedy::Rewrite {
                review.insert(REWRITABLE.into(), true.into());
            }
            if refused.remedy == Remedy::MissingReview {
                review.insert(MISSING_REVIEW.into(), true.into());
            }
            if refused.remedy == Remedy::FinalReview {
                review.insert(FINAL_REVIEW.into(), true.into());
            }
        }
        None => {}
    }
    debug_assert!(!(review.contains_key(REVIEWER_AGENTS) && review.contains_key(UNVERIFIED)));
}

/// Record an incomplete review delivery on `structured` (Archon-owned fields),
/// replacing any agent-written review status so committed work delivers with
/// `REVIEW: incomplete: <reason>; open blocking findings: <count>`.
pub fn record_incomplete(structured: &mut Value, reason: &str, open_blockers: &[String]) {
    let reason = one_line(reason);
    assert!(!reason.is_empty(), "an incomplete delivery states why");
    let Some(root) = structured.as_object_mut() else {
        return;
    };
    let entry = root
        .entry("review")
        .or_insert_with(|| serde_json::json!({"verdict": "incomplete"}));
    if !entry.is_object() {
        *entry = serde_json::json!({"verdict": "incomplete"});
    }
    let review = entry.as_object_mut().expect("review object");
    for key in ARCHON_KEYS {
        review.remove(key);
    }
    review.insert("verdict".into(), "incomplete".into());
    review.insert(INCOMPLETE_REASON.into(), reason.into());
    let blockers: Vec<Value> = open_blockers
        .iter()
        .map(|b| Value::from(one_line(b)))
        .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
        .collect();
    review.insert(OPEN_BLOCKERS.into(), Value::Array(blockers));
}

/// Put on a checked pass what each of the `reads` returned, by reviewer agent id.
pub fn record_reads(structured: &mut Value, reads: &[(String, Verdict)]) {
    let review = structured.get_mut("review").and_then(Value::as_object_mut);
    let review = review.expect("read verdicts belong to a checked pass");
    assert!(!reads.is_empty(), "a checked pass has a verdict read");
    let entries = reads.iter().map(|(agent, v)| {
        serde_json::json!({
            "agent": agent,
            "verdict": if v.pass { "pass" } else { "fail" },
            "head": v.head,
            "base": v.base,
            "findings": v.findings,
        })
    });
    review.insert(REVIEWER_VERDICTS.into(), entries.collect());
}

/// Put on a checked pass the full commit its counted passes were held to:
/// the branch head when Archon checked it.
pub fn record_reviewed_head(structured: &mut Value, head: &str) {
    assert!(
        matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit()),
        "a reviewed head is a full commit id"
    );
    let review = structured.get_mut("review").and_then(Value::as_object_mut);
    let review = review.expect("a reviewed head belongs to a checked pass");
    assert!(
        review.contains_key(REVIEWER_AGENTS) && !review.contains_key(UNVERIFIED),
        "a reviewed head is recorded on a pass Archon found"
    );
    review.insert(REVIEWED_HEAD.into(), head.into());
}

/// Put on a checked pass with a reviewed head the commit the change its
/// reviewers read started at: a review item's fork from GitHub's base.
pub fn record_reviewed_fork(structured: &mut Value, fork: &str) {
    assert!(is_full_id(fork), "a reviewed fork is a full commit id");
    let review = structured.get_mut("review").and_then(Value::as_object_mut);
    let review = review.expect("a reviewed fork belongs to a checked pass");
    assert!(
        review.contains_key(REVIEWED_HEAD) && !review.contains_key(UNVERIFIED),
        "a reviewed fork is recorded beside the head Archon held the pass to"
    );
    review.insert(REVIEWED_FORK.into(), fork.into());
}

/// The commit a stored result's checked pass was held to; `None` unless it
/// holds a pass that counts and Archon recorded that commit.
pub fn reviewed_head(structured: Option<&Value>) -> Option<String> {
    passed_commit(structured, REVIEWED_HEAD)
}

/// Where the change a stored result's checked pass covered started; `None`
/// unless it holds a pass that counts and Archon recorded that commit.
pub fn reviewed_fork(structured: Option<&Value>) -> Option<String> {
    passed_commit(structured, REVIEWED_FORK)
}

/// The reviewers, model and agent, Archon verified for a stored result's pass
/// that counts, as it recorded them; `None` unless it holds one.
pub fn verified_pass(structured: Option<&Value>) -> Option<Vec<Reviewer>> {
    let Ok(Evidence::Passed { reviewers }) = Evidence::parse(structured) else {
        return None;
    };
    assert!(
        !reviewers.is_empty(),
        "a pass that counts names its reviewers"
    );
    assert!(
        reviewers.iter().all(|r| !r.agent.is_empty()),
        "each reviewer named"
    );
    Some(reviewers)
}

/// The reviewer agents of [`verified_pass`].
pub fn verified_reviewers(structured: Option<&Value>) -> Option<Vec<String>> {
    let reviewers = verified_pass(structured)?;
    Some(reviewers.into_iter().map(|r| r.agent).collect())
}

/// The full commit Archon recorded under `key` on a pass that counts.
fn passed_commit(structured: Option<&Value>, key: &str) -> Option<String> {
    assert!(ARCHON_KEYS.contains(&key), "only Archon records a commit");
    let Ok(Evidence::Passed { .. }) = Evidence::parse(structured) else {
        return None;
    };
    let commit = structured?.get("review")?.get(key)?.as_str()?;
    is_full_id(commit).then(|| commit.to_ascii_lowercase())
}

/// Whether `commit` is a full SHA-1 or SHA-256 commit id.
fn is_full_id(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Put on a checked pass the reviewer ids Archon corrected, one line each.
/// None adds no key.
pub fn record_corrections(structured: &mut Value, corrections: &[String]) {
    if corrections.is_empty() {
        return;
    }
    let review = structured.get_mut("review").and_then(Value::as_object_mut);
    let review = review.expect("a corrected id belongs to a checked pass");
    review.insert(REVIEWER_CORRECTIONS.into(), corrections.to_vec().into());
}

/// One line per reviewer verdict and id correction a result records, for `archon show`.
pub fn verdict_lines(structured: Option<&Value>) -> Vec<String> {
    let review = structured.and_then(|s| s.get("review"));
    let mut lines = Vec::new();
    let corrections = review.and_then(|r| r.get(REVIEWER_CORRECTIONS));
    for note in corrections.and_then(Value::as_array).into_iter().flatten() {
        lines.push(format!(
            "reviewer id corrected: {}",
            note.as_str().unwrap_or("?")
        ));
    }
    let reads = review.and_then(|r| r.get(REVIEWER_VERDICTS));
    for read in reads.and_then(Value::as_array).into_iter().flatten() {
        let text = |key: &str| read.get(key).and_then(Value::as_str).unwrap_or("?");
        let base = read
            .get("base")
            .and_then(Value::as_str)
            .unwrap_or("whole change");
        let findings = match read.get("findings").and_then(Value::as_u64) {
            Some(n) => format!("{n} finding(s)"),
            None => "findings not counted".to_owned(),
        };
        lines.push(format!(
            "reviewer {}: {} at {} from {base}, {findings}",
            text("agent"),
            text("verdict"),
            text("head")
        ));
    }
    lines
}

/// Put on a checked pass the `agents` Archon added to anchor its named delta
/// reads, so the record shows what its coverage rests on. None adds no key.
pub fn record_implicit(structured: &mut Value, agents: &[String]) {
    if agents.is_empty() {
        return;
    }
    let review = structured.get_mut("review").and_then(Value::as_object_mut);
    let review = review.expect("an implicit reviewer anchors a checked pass");
    assert!(
        review.contains_key(REVIEWER_AGENTS) && !review.contains_key(UNVERIFIED),
        "implicit reviewers are recorded on a pass Archon found"
    );
    review.insert(IMPLICIT_REVIEWER_AGENTS.into(), agents.to_vec().into());
}

/// `text` as one trimmed line, capped as a summary's line is: the read the
/// outcome store shares, so both take the same verdict from a review.
fn one_line(text: &str) -> String {
    archon_core::run::review_field(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A result read with no finding recorded before it.
    fn first_read(summary: &str, structured: Option<&Value>) -> Result<Verdict, String> {
        Verdict::read_result(summary, structured, &BTreeSet::new())
    }

    const ONE: ReviewDuty = ReviewDuty {
        reviewers: 1,
        may_skip: false,
        records_verdict: false,
    };
    const ONE_OR_SKIP: ReviewDuty = ReviewDuty {
        reviewers: 1,
        may_skip: true,
        records_verdict: false,
    };
    const THREE: ReviewDuty = ReviewDuty {
        reviewers: 3,
        may_skip: false,
        records_verdict: false,
    };

    fn read(structured: Value) -> Result<Evidence, String> {
        read_with(Some(&structured), ONE_OR_SKIP)
    }

    fn read_with(structured: Option<&Value>, duty: ReviewDuty) -> Result<Evidence, String> {
        Evidence::read(structured, duty).map_err(|refused| refused.to_string())
    }

    const HEAD: &str = "abcdef1234567";

    /// The blocking finding IDs a review held open before a re-review.
    fn open_before() -> BTreeSet<String> {
        ["agt_first:1", "agt_first:2"].map(str::to_owned).into()
    }

    /// A result read with no finding ID recorded, before which `open` blockers were.
    fn read_after(
        summary: &str,
        structured: Option<&Value>,
        open: &BTreeSet<String>,
    ) -> Result<Verdict, String> {
        let rounds = PriorRounds::default();
        Verdict::read_result_settling(summary, structured, (&BTreeSet::new(), &rounds), open)
    }

    /// The live precheck of `structured` under an empty summary, no finding ID recorded.
    fn open_in_pass(structured: &Value, rounds: &PriorRounds) -> bool {
        pass_with_open_blockers("", structured, (&BTreeSet::new(), rounds))
    }

    /// Whether `structured` could settle as the gate reads it, no finding ID recorded.
    fn settles_as_read(structured: &Value, rounds: &PriorRounds) -> bool {
        could_settle_as_read("", structured, (&BTreeSet::new(), rounds))
    }

    /// A re-review's structured pass that resolves `resolved`, listing `findings`.
    fn re_review(resolved: &[&str], findings: Value) -> Value {
        json!({"verdict": "pass", "head": HEAD, "findings": findings, "resolved_findings": resolved})
    }

    #[test]
    fn a_re_review_that_resolves_every_open_blocker_passes_whatever_its_prose_says_of_them() {
        let both = re_review(&["agt_first:1", "agt_first:2"], json!([]));
        for prose in [
            "Verdict: PASS. The blocker was fixed.",
            "Verdict: pass. Both blocking findings are verified fixed.",
            "Verdict: PASS.\nThe blockers were fixed.\nTests pass.",
        ] {
            let read = read_after(prose, Some(&both), &open_before());
            assert!(
                read.as_ref().is_ok_and(|read| read.pass),
                "{prose}: {read:?}"
            );
            // With no record of earlier blockers, its prose disputes it as before.
            assert!(
                read_after(prose, Some(&both), &BTreeSet::new()).is_err(),
                "{prose}"
            );
        }
        let follow_up = json!([{"description": "rename x", "blocking": false}]);
        let with_follow_up = re_review(&["agt_first:1", "agt_first:2"], follow_up);
        let prose = "Verdict: PASS. The blocker was fixed.";
        assert!(read_after(prose, Some(&with_follow_up), &open_before()).is_ok());
        let advisory = json!([{"description": "rename x", "severity": "minor"}]);
        let with_advisory = re_review(&["agt_first:1", "agt_first:2"], advisory);
        let read = read_after(prose, Some(&with_advisory), &open_before());
        assert!(
            read.is_ok_and(|read| read.pass),
            "an advisory point settles"
        );
    }

    /// Delta reviewers confirmed blockers as objects (`id` beside `summary`, or
    /// `resolution`, `risk` and a `checks` list), some with no structured `verdict`:
    /// each confirmed ID is read, and settles the pass's prose about the blockers.
    #[test]
    fn a_delta_pass_confirming_blockers_as_objects_resolves_them() {
        let base = "1234567abcdef";
        let shapes = [
            json!([{"id": "agt_first:1", "summary": "null check added"},
                {"id": "agt_first:2", "summary": "lock released"}]),
            json!([{"id": "agt_first:1", "resolution": "guarded", "risk": "low"},
                {"id": "agt_first:2", "resolution": "released", "risk": "low"}]),
        ];
        let lines = format!("The blockers were fixed.\nhead: {HEAD}\nbase: {base}\nVERDICT: PASS");
        for resolved in shapes {
            let stated = json!({"verdict": "pass", "base": base, "head": HEAD, "findings": [],
                "resolved_findings": resolved, "checks": ["cargo test: ok"]});
            let mut unstated = stated.clone();
            unstated.as_object_mut().unwrap().remove("verdict");
            for (summary, structured) in [(FIXED_PROSE, &stated), (lines.as_str(), &unstated)] {
                let read = read_after(summary, Some(structured), &open_before());
                let read = read.unwrap_or_else(|why| panic!("{structured}: {why}"));
                assert!(read.pass && read.base.as_deref() == Some(base));
                assert_eq!(read.resolved_findings, ["agt_first:1", "agt_first:2"]);
            }
        }
        let partly = json!({"verdict": "pass", "head": HEAD, "findings": [],
            "resolved_findings": [{"id": "agt_first:1", "summary": "guarded"}]});
        let read = read_after(FIXED_PROSE, Some(&partly), &open_before());
        assert!(
            read.is_err(),
            "one blocker left open still disputes the prose"
        );
    }

    const FIXED_PROSE: &str = "Verdict: PASS. The blockers were fixed.";

    /// A live pass is refused, and settles nothing, only beside a finding
    /// [`ReviewFinding`] reads as a blocker: an unmarked advisory severity is none.
    #[test]
    fn a_pass_beside_an_unmarked_advisory_finding_is_no_pass_with_open_blockers() {
        let pass = |finding: Value| json!({"verdict": "pass", "head": HEAD, "findings": [finding]});
        for advisory in [
            json!({"description": "rename x", "severity": "minor"}),
            json!({"description": "rename x", "severity": "Nit"}),
            json!({"description": "rename x", "severity": "high", "blocking": false}),
        ] {
            assert!(
                !open_in_pass(&pass(advisory.clone()), &PriorRounds::default()),
                "{advisory}"
            );
            assert!(could_settle(&pass(advisory.clone())), "{advisory}");
        }
        let legacy = PriorRounds {
            issued_before_probes: true,
            ..PriorRounds::default()
        };
        let probe = json!({"command": "cargo test", "expected": "ok", "observed": "FAILED"});
        for blocker in [
            json!({"description": "data loss"}),
            json!({"description": "data loss", "severity": "minor", "blocking": true, "citation": "the request", "probe": probe}),
            json!({"description": "data loss", "severity": "high"}),
        ] {
            let proven = blocker.get("probe").is_some();
            let open = open_in_pass(&pass(blocker.clone()), &PriorRounds::default());
            assert_eq!(
                open, proven,
                "only a proven blocker holds a pass open: {blocker}"
            );
            assert!(open_in_pass(&pass(blocker.clone()), &legacy));
            assert!(!could_settle(&pass(blocker.clone())), "{blocker}");
            let as_read = settles_as_read(&pass(blocker.clone()), &PriorRounds::default());
            assert_eq!(as_read, !proven, "{blocker}");
            assert!(!settles_as_read(&pass(blocker.clone()), &legacy));
        }
        let advisory_fail = json!({"verdict": "fail", "head": HEAD,
            "findings": [{"description": "rename x", "severity": "minor"}]});
        assert!(!could_settle(&advisory_fail), "a fail settles nothing");
        let read = Verdict::read_result("", Some(&advisory_fail), &BTreeSet::new()).unwrap();
        assert!(!read.pass, "a fail always fails, even with only follow-ups");
    }

    /// After a fail, the precheck reads a new test gap as the gate does: a follow-up, yet
    /// a blocker on a first read or beside a fail of the same head.
    #[test]
    fn the_precheck_reads_a_new_test_gap_after_a_fail_as_the_gate_does() {
        let probe = json!({"command": "cargo test", "expected": "ok", "observed": "FAILED"});
        let gap = json!({"title": "coverage", "category": "test-gap", "blocking": true,
            "citation": "the request", "probe": probe});
        let mixed = json!({"verdict": "pass", "head": HEAD,
            "findings": [{"title": "follow up", "blocking": true}, gap]});
        let later = PriorRounds {
            after_a_fail: true,
            ..PriorRounds::default()
        };
        let gate = Verdict::read_result_settling(
            "",
            Some(&mixed),
            (&BTreeSet::new(), &later),
            &BTreeSet::new(),
        );
        assert_eq!(gate.map(|r| (r.pass, r.blocking)), Ok((true, Some(0))));
        assert!(!open_in_pass(&mixed, &later));
        assert!(settles_as_read(&mixed, &later));
        assert!(
            open_in_pass(&mixed, &PriorRounds::default()),
            "a first read's gap blocks"
        );
        let parallel = PriorRounds {
            failed_heads: [HEAD.to_ascii_lowercase()].into(),
            ..PriorRounds::default()
        };
        let upper = json!({"verdict": "pass", "head": HEAD.to_ascii_uppercase(),
            "findings": mixed["findings"].clone()});
        assert!(open_in_pass(&upper, &parallel), "one head in any case");
        assert!(!settles_as_read(&upper, &parallel));
    }

    /// The live precheck classifies a result as the gate does: one head however it is
    /// written, and a re-review however it answers an ID recorded earlier.
    #[test]
    fn the_live_precheck_classifies_a_result_as_the_gate_does() {
        let probe = json!({"command": "cargo test", "expected": "ok", "observed": "FAILED"});
        let gap = json!({"title": "coverage", "category": "test-gap", "blocking": true,
            "citation": "the request", "probe": probe});
        let none = BTreeSet::new();
        let parallel = PriorRounds {
            failed_heads: [HEAD.to_owned()].into(),
            ..PriorRounds::default()
        };
        let capitals = format!("{}...", HEAD.to_ascii_uppercase());
        for head in [capitals, format!(" {HEAD}\u{2026} "), HEAD[..8].to_owned()] {
            let first = json!({"verdict": "pass", "head": head, "findings": [gap]});
            let gate = Verdict::read_result_settling("", Some(&first), (&none, &parallel), &none);
            assert!(gate.is_err(), "{head}: the gap of a parallel read blocks");
            assert!(
                pass_with_open_blockers("", &first, (&none, &parallel)),
                "{head}"
            );
            assert!(
                !could_settle_as_read("", &first, (&none, &parallel)),
                "{head}"
            );
        }
        // An ID recorded as a follow-up is no blocker of the rounds, yet answering it re-reviews.
        let earlier: BTreeSet<String> = ["agt_prior:1".to_owned()].into();
        let rounds = PriorRounds::default();
        let answers = json!({"verdict": "pass", "head": HEAD, "findings": [gap],
            "resolved_findings": ["agt_prior:1"]});
        let stated = json!({"verdict": "pass", "head": HEAD, "findings": [gap]});
        for (summary, structured) in [(String::new(), &answers), (answers.to_string(), &stated)] {
            let before = (&earlier, &rounds);
            let gate = Verdict::read_result_settling(&summary, Some(structured), before, &none);
            assert_eq!(gate.map(|read| read.pass), Ok(true), "{summary}");
            assert!(
                !pass_with_open_blockers(&summary, structured, before),
                "{summary}"
            );
            assert!(
                could_settle_as_read(&summary, structured, before),
                "{summary}"
            );
        }
        assert!(
            pass_with_open_blockers("", &stated, (&earlier, &rounds)),
            "a first read that answers no earlier ID keeps its gap blocking"
        );
    }

    #[test]
    fn blocker_mentions_stay_disputed_unless_every_open_blocker_is_resolved_by_id() {
        let prose = "Verdict: PASS. The blocker was fixed.";
        let open = open_before();
        let blocking = json!([{"description": "auth bypass", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
        let unmarked = json!([{"description": "auth bypass", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
        let both = ["agt_first:1", "agt_first:2"];
        let unproven = re_review(
            &both,
            json!([{"description": "auth bypass", "blocking": true}]),
        );
        let read = read_after(prose, Some(&unproven), &open).unwrap();
        assert!(
            read.pass,
            "an unproven blocker beside the resolved IDs is a follow-up"
        );
        for structured in [
            re_review(&["agt_first:1"], json!([])),
            re_review(&["agt_other:1", "agt_other:2"], json!([])),
            re_review(&["agt_first:1", "agt_first:3"], json!([])),
            re_review(&[], json!([])),
            re_review(&both, blocking),
            re_review(&both, unmarked),
            re_review(&both, json!("none")),
            json!({"verdict": "pass", "head": HEAD, "findings": [], "resolved_findings": "agt_first:1"}),
        ] {
            let read = read_after(prose, Some(&structured), &open);
            assert!(read.is_err(), "{structured}: {read:?}");
        }
        let settled = re_review(&both, json!([]));
        let none_open = BTreeSet::new();
        assert!(read_after(prose, Some(&settled), &none_open).is_err());
        assert!(read_after(prose, None, &open).is_err());
        let failed =
            json!({"verdict": "fail", "head": HEAD, "findings": [], "resolved_findings": both});
        let read = read_after(prose, Some(&failed), &open).unwrap();
        assert!(!read.pass, "a fail always fails");
    }

    /// What the merge-gate reviews of #512 found passing: disputed with no
    /// settled blockers, and still disputed by any other check when settled.
    #[test]
    fn the_reviewed_mixed_passes_stay_disputed() {
        let settled = re_review(&["agt_first:1", "agt_first:2"], json!([]));
        for prose in [
            "Verdict: PASS. The blocker was fixed. Authentication bypass in login.rs.",
            "Verdict: PASS (risk high). All five blocking findings are verified fixed.",
            "Verdict: PASS. No open issues were investigated.",
            "Verdict: PASS.\nThe blocker was fixed.\nIt remains open.",
            "Verdict: PASS. The blocker was fixed. It remains open.",
            "Verdict: PASS. The blocker was fixed. It reopened.",
            "Verdict: PASS. The blocker was fixed. It regressed.",
        ] {
            let read = read_after(prose, Some(&settled), &BTreeSet::new());
            assert!(read.is_err(), "{prose}: {read:?}");
        }
        for prose in [
            "Verdict: PASS (risk high). All five blocking findings are verified fixed.",
            "Verdict: PASS. No open issues were investigated.",
            "Verdict: PASS. The blocker was fixed. Tests still fail.",
            "Verdict: FAIL. The blockers were fixed.",
        ] {
            let read = read_after(prose, Some(&settled), &open_before());
            assert!(read.is_err(), "{prose}: {read:?}");
        }
        let split = "Verdict: PASS.\nNothing remains\nopen.";
        assert!(read_after(split, Some(&settled), &open_before()).is_ok());
    }

    #[test]
    fn a_result_in_a_fenced_json_block_or_a_verdict_line_is_a_verdict() {
        let fenced = format!(
            "Done.\n```json\n{{\"verdict\": \"FAIL\", \"head\": \"{HEAD}\", \"findings\": [{{}}, {{}}]}}\n```\n"
        );
        assert_eq!(
            first_read(&fenced, None).unwrap_err(),
            "its finding is unreadable: {}"
        );
        let fenced = fenced.replace(
            "{}, {}",
            "{\"title\":\"first\",\"citation\":\"t\",\"probe\":{\"command\":\"t\",\"expected\":\"t\",\"observed\":\"t\"}}, {\"title\":\"second\",\"citation\":\"t\",\"probe\":{\"command\":\"t\",\"expected\":\"t\",\"observed\":\"t\"}}",
        );
        let read = first_read(&fenced, None).unwrap();
        assert!(!read.pass && read.head == HEAD && read.findings == Some(2));
        let line = format!("Looks right.\nhead: {HEAD}\nbase: 1234567abc\nverdict: Pass\n");
        let read = first_read(&line, None).unwrap();
        assert!(read.pass && read.head == HEAD && read.base.as_deref() == Some("1234567abc"));
        assert_eq!(read.findings, None);
    }

    #[test]
    fn a_fenced_verdict_contradicting_the_final_line_is_refused() {
        let text = format!(
            "```json\n{{\"verdict\": \"pass\", \"head\": \"{HEAD}\"}}\n```\nhead: {HEAD}\nVERDICT: FAIL"
        );
        let error = first_read(&text, None).unwrap_err();
        assert!(error.contains("disagree"), "{error}");
    }

    #[test]
    fn verdict_format_regression_reaches_the_reviewer_result_reader() {
        let summary = json!({
            "summary": format!("1. **Review Verdict :**\n   `PaSs`\n2. **Head:** `{HEAD}`"),
            "structured": {"base": "1234567", "findings": []},
        });
        let verdict = Verdict::read_result(&summary.to_string(), None, &BTreeSet::new()).unwrap();
        assert!(verdict.pass);
        assert_eq!(verdict.head, HEAD);
        assert_eq!(verdict.base.as_deref(), Some("1234567"));
        assert_eq!(verdict.findings, Some(0));

        for summary in [
            format!("Files checked.\n**Round 3 verdict: Approve, 0 blockers.**\nHead: {HEAD}"),
            format!("## Review Verdict\n\n**APPROVED**\n- **Head:** `{HEAD}`"),
        ] {
            let verdict = Verdict::read_result(&summary, None, &BTreeSet::new()).unwrap();
            assert!(verdict.pass, "{summary}");
            assert_eq!(verdict.head, HEAD);
        }
    }

    #[test]
    fn verdict_format_regression_refuses_conflicting_reviewer_results() {
        let pass = json!({"verdict": "pass", "head": HEAD});
        let conflicting = json!({"verdict": "pass", "status": "fail", "head": HEAD});
        assert!(Verdict::read(Some(&conflicting)).is_err());
        for summary in [
            "VERDICT: FAIL\nVERDICT: PASS".to_owned(),
            format!("```json\n{pass}\n```\nDo not merge yet."),
            json!({"summary": "VERDICT: PASS\nhead: 1234567", "structured": pass}).to_string(),
        ] {
            assert!(
                Verdict::read_result(&summary, Some(&pass), &BTreeSet::new()).is_err(),
                "{summary}"
            );
        }
    }

    #[test]
    fn approval_and_pass_settle_findings_under_the_same_rules() {
        for (word, settles) in [
            ("approve", true),
            ("pass", true),
            ("fail", false),
            ("incomplete", false),
        ] {
            let mut verdict =
                json!({"verdict": word, "findings": [], "resolved_findings": ["agt_prior:1"]});
            assert_eq!(could_settle(&verdict), settles, "{word}");
            verdict["findings"] = json!([{"severity": "blocker", "summary": "still open"}]);
            assert!(!could_settle(&verdict), "{word}");
        }
    }

    #[test]
    fn verdict_format_regression_keeps_fail_and_incomplete_findings() {
        for word in ["fAiL", "Incomplete"] {
            let record = json!({
                "verdict": word, "head": HEAD, "base": "1234567", "risk": "medium",
                "findings": [
                    {"path": "", "file": "src/parse.rs", "line": 12, "summary": "Drops final input",
                     "blocking": true, "citation": "Process every input", "probe": {
                         "command": "test-last", "expected": "keeps input", "observed": "drops input"
                     }},
                    {"path": "src/out.rs", "line": 7, "description": "Writes an empty result",
                     "severity": "blocker", "citation": "Write an output", "probe": {
                         "command": "test-out", "expected": "nonempty", "observed": "empty"
                     }},
                    {"area": "UI", "line": 4, "evidence": "Spacing differs", "blocking": false},
                    {"evidence": {"output": "A representative sample is missing"}, "blocking": false}
                ],
                "resolved_findings": ["agt_prior:1"]
            });
            let summary = format!("~~~JSON\n{record}\n~~~");
            let verdict = Verdict::read_result(&summary, None, &BTreeSet::new()).unwrap();
            assert!(!verdict.pass, "{word}");
            assert_eq!(verdict.findings, Some(4));
            assert_eq!(verdict.blocking, Some(2));
            assert_eq!(verdict.resolved_findings, ["agt_prior:1"]);
            assert_eq!(
                verdict.listed_findings[0].path.as_deref(),
                Some("src/parse.rs")
            );
            assert_eq!(verdict.listed_findings[0].recorded_id, None);
            assert!(
                verdict.listed_findings[0]
                    .description
                    .contains("src/parse.rs:12")
            );
            assert!(verdict.listed_findings[2].description.contains("UI:4"));

            let restated = json!({"verdict": word, "head": HEAD, "findings": [
                {"description": "Consider another example", "blocking": false}
            ]});
            let verdict =
                Verdict::read_result(&restated.to_string(), None, &BTreeSet::new()).unwrap();
            assert!(!verdict.pass, "{word} must stand beside follow-ups");
            assert_eq!(verdict.blocking, Some(0));
        }
    }

    #[test]
    fn prose_without_a_verdict_is_refused_with_what_to_do() {
        let prose = "Blocking findings: the parser drops the tail.";
        let error = first_read(prose, None).unwrap_err();
        assert!(
            error.contains("VERDICT: PASS") && error.contains("JSON verdict"),
            "{error}"
        );
        let two = "```json\n{}\n```\n```json\n{}\n```";
        assert!(first_read(two, None).is_err(), "two blocks are no verdict");
        let headless = first_read("VERDICT: PASS", None).unwrap_err();
        assert!(headless.contains("head: <commit>"), "{headless}");
        let unclear = first_read("VERDICT: looks fine", None).unwrap_err();
        assert!(unclear.contains("\"VERDICT: looks fine\""), "{unclear}");
        assert!(unclear.contains("VERDICT: FAIL"), "{unclear}");
    }

    #[test]
    fn a_pass_that_states_changes_are_needed_is_held_not_read_as_a_pass() {
        for tail in [
            "Changes needed in the parser.",
            "Issues found: the tail is dropped.",
            "Still broken on empty input.",
            ", but tests fail",
        ] {
            let held = format!("Verdict: pass. {tail}\nhead: {HEAD}\nbase: 1234567");
            let error = first_read(&held, None).unwrap_err();
            assert!(error.contains(tail), "{tail}: {error}");
        }
        for tail in ["No issues found.", "Nothing is broken."] {
            let kept = format!("Verdict: pass. {tail}\nhead: {HEAD}\nbase: 1234567");
            assert!(first_read(&kept, None).unwrap().pass, "{tail}");
        }
    }

    #[test]
    fn a_verdict_line_is_read_wherever_it_stands_beside_structured_without_one() {
        let late = format!("Prose first.\n\n**Verdict:** PASS\nhead: {HEAD}");
        assert!(first_read(&late, None).unwrap().pass);
        let mid = format!("**Verdict:** PASS\nhead: {HEAD}\nThen more prose.");
        assert!(first_read(&mid, None).unwrap().pass);
        let held = format!("**Verdict:** PASS\nhead: {HEAD}\nThen more prose, but CI is red.");
        assert!(
            first_read(&held, None).is_err(),
            "prose may take a pass back"
        );
        let findings = json!({"head": HEAD, "base": "1234567", "findings": [{"title": "nit", "blocking": false}]});
        let read = first_read("Two nits.\nVERDICT: Passed", Some(&findings)).unwrap();
        assert!(read.pass && read.head == HEAD);
        assert_eq!(
            (read.base.as_deref(), read.findings),
            (Some("1234567"), Some(1))
        );
        let in_result = json!({"result": "FAILED", "head": HEAD});
        assert!(!first_read("", Some(&in_result)).unwrap().pass);
        let abbreviated = format!("VERDICT: PASS\nhead: {}", &HEAD[..7]);
        let read = first_read(&abbreviated, Some(&findings)).unwrap();
        assert_eq!(read.head, HEAD);
        let json_verdict = json!({"verdict": "pass"}).to_string();
        let commits = json!({"head": HEAD, "findings": []});
        let read = first_read(&json_verdict, Some(&commits)).unwrap();
        assert!(read.pass && read.head == HEAD && read.findings == Some(0));
    }

    #[test]
    fn a_malformed_or_quoted_verdict_never_reads_as_a_pass() {
        for given in [json!(""), json!(null), json!(true), json!("  ")] {
            let structured = json!({"verdict": given, "head": HEAD, "status": "pass"});
            let refused = first_read("VERDICT: PASS", Some(&structured));
            assert!(refused.is_err(), "{structured}: {refused:?}");
        }
        let quoted = format!("Example:\n> VERDICT: PASS\n\nVERDICT: not passed\nhead: {HEAD}");
        let refused = first_read(&quoted, Some(&json!({"head": HEAD}))).unwrap_err();
        assert!(refused.contains("\"VERDICT: not passed\""), "{refused}");
        for said in ["PASS or FAIL", "PASS, or FAIL", "PASS (or FAIL)"] {
            let choice = format!("VERDICT: {said}\nhead: {HEAD}");
            assert!(first_read(&choice, None).is_err(), "{said}");
        }
        let failed = json!({"result": "FAIL — tests failed", "head": HEAD});
        let read = first_read("VERDICT: PASS", Some(&failed)).unwrap();
        assert!(!read.pass, "the structured result decides");
        let content = format!("```text\n```not-a-close\nVERDICT: PASS\n```\nhead: {HEAD}");
        assert!(first_read(&content, None).is_err());
        let indented = format!("```\n    ```\nVERDICT: PASS\n```\nhead: {HEAD}");
        assert!(first_read(&indented, None).is_err());
        let mixed = format!("```\n \t```\nVERDICT: PASS\n```\nhead: {HEAD}");
        assert!(first_read(&mixed, None).is_err());
        let tabbed = format!(" \tVERDICT: PASS\nhead: {HEAD}");
        assert!(first_read(&tabbed, None).is_err());
        let opening = json!({"status": "FAIL — tests failed\nVERDICT: PASS", "head": HEAD});
        assert!(!first_read("VERDICT: PASS", Some(&opening)).unwrap().pass);
        let choice = json!({"status": "PASS or FAIL", "head": HEAD});
        let refused = first_read("VERDICT: PASS", Some(&choice)).unwrap_err();
        assert!(refused.contains("\"PASS or FAIL\""), "{refused}");
        let explained = format!("VERDICT: PASS — all tests pass\nhead: {HEAD}");
        assert!(first_read(&explained, None).unwrap().pass);
        let pass = json!({"verdict": "pass", "head": HEAD});
        for summary in ["VERDICT: FAIL", "VERDICT: PASS — CI must pass before merge"] {
            let refused = first_read(summary, Some(&pass)).unwrap_err();
            assert!(
                refused.contains("summary's final `VERDICT:` line"),
                "{refused}"
            );
        }
        let failed = json!({"verdict": "fail", "head": HEAD, "findings": [{"title": "defect"}]});
        for summary in [failed.to_string(), format!("```json\n{failed}\n```")] {
            let refused = first_read(&summary, Some(&pass)).unwrap_err();
            assert!(refused.contains("JSON verdict does not"), "{refused}");
        }
        assert!(first_read("VERDICT: PASS", Some(&pass)).unwrap().pass);
        let evidence = json!({"head": HEAD, "findings": [{"severity": "blocking", "title": "loss", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]});
        let refused = first_read("VERDICT: PASS", Some(&evidence)).unwrap_err();
        assert!(refused.contains("lists a blocking finding"), "{refused}");
        for key in ["result", "status"] {
            let failed = json!({key: "fail", "head": HEAD}).to_string();
            assert!(first_read(&failed, Some(&pass)).is_err(), "{key}");
        }
        let wrapped = json!({"summary": "VERDICT: FAIL", "structured": pass}).to_string();
        assert!(first_read(&wrapped, None).is_err());
        assert!(first_read(&wrapped, Some(&pass)).is_err());
        let blocked =
            json!({"verdict": "pass", "head": HEAD, "findings": [{"severity": "blocking"}]});
        let refused = first_read("", Some(&blocked)).unwrap_err();
        assert_eq!(
            refused,
            "its finding is unreadable: {\"severity\":\"blocking\"}"
        );
        let held = format!("VERDICT: PASS — merge only with green CI\nhead: {HEAD}");
        assert!(first_read(&held, None).is_err());
        let trailing = format!("VERDICT: PASS\nhead: {HEAD}\nDo not merge yet.");
        assert!(first_read(&trailing, None).is_err());
        let pass = json!({"verdict": "pass", "head": HEAD});
        let fenced = format!("```json\n{pass}\n```\nVERDICT: not passed");
        let refused = first_read(&fenced, None).unwrap_err();
        assert!(refused.contains("\"VERDICT: not passed\""), "{refused}");
    }

    #[test]
    fn a_pass_stated_with_prose_after_it_agrees_and_a_refusal_quotes_its_line() {
        let pass = json!({"verdict": "pass", "head": HEAD, "findings": []});
        for summary in [
            "Verdict: pass. No blocking findings; the change is covered by tests.",
            "Checked the diff.\n\n**VERDICT: PASS**",
        ] {
            let read = first_read(summary, Some(&pass)).unwrap();
            assert!(read.pass, "{summary}");
            assert_eq!(read.blocking, Some(0), "{summary}");
        }
        let lines = format!("- verdict: pass. Nothing to fix.\nhead: {HEAD}");
        assert!(first_read(&lines, None).unwrap().pass);
        let held = "Verdict: pass. Do not merge until CI is green.";
        let refused = first_read(held, Some(&pass)).unwrap_err();
        assert!(refused.contains(&format!("reads {held:?}")), "{refused}");
        let long = format!("Verdict: pass — but {}", "x ".repeat(500));
        let refused = first_read(&long, Some(&pass)).unwrap_err();
        assert!(
            refused.contains("reads \"Verdict: pass — but x x"),
            "{refused}"
        );
        assert!(
            refused.len() < long.len(),
            "the quote is clipped: {refused}"
        );
        let blocked = json!({"verdict": "pass", "head": HEAD, "findings": [{"title": "defect", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]});
        let refused = first_read("Verdict: pass.", Some(&blocked)).unwrap_err();
        assert!(refused.contains("lists a blocking finding"), "{refused}");
        let unreadable = json!({"verdict": "pass", "head": HEAD, "findings": [{"blocking": true}]});
        assert_eq!(
            first_read("Verdict: pass.", Some(&unreadable)).unwrap_err(),
            "its finding is unreadable: {\"blocking\":true}"
        );
    }

    #[test]
    fn an_example_commit_never_stands_for_the_one_the_review_read() {
        let read_commits = json!({"head": HEAD, "base": "1234567"});
        let newer = "fedcba9876543";
        for example in [
            format!("Example:\n```\nhead: {newer}\nbase: 7654321\n```\nVERDICT: PASS"),
            format!("Example:\n> head: {newer}\n\nVERDICT: PASS"),
            format!("- Example:\n  head: {newer}\n\nVERDICT: PASS"),
        ] {
            let read = first_read(&example, Some(&read_commits)).unwrap();
            assert_eq!(read.head, HEAD, "{example:?}");
            assert_eq!(read.base.as_deref(), Some("1234567"), "{example:?}");
        }
        let fenced_only = format!("```\nhead: {newer}\n```\nVERDICT: PASS");
        assert!(first_read(&fenced_only, None).is_err());
        let pass = json!({"verdict": "pass"});
        for label in ["head", "base"] {
            let other = format!("VERDICT: PASS\n{label}: {newer}");
            let refused = first_read(&other, Some(&read_commits)).unwrap_err();
            assert!(refused.contains("names two commits"), "{refused}");
            let json_line = format!("```json\n{pass}\n```\n{label}: {newer}");
            let refused = first_read(&json_line, Some(&read_commits)).unwrap_err();
            assert!(refused.contains("names two commits"), "{refused}");
            let mut own = json!({"verdict": "pass", "head": HEAD, "base": "1234567"});
            own[label] = json!(newer);
            let refused = first_read(&own.to_string(), Some(&read_commits)).unwrap_err();
            assert!(refused.contains("names two commits"), "{refused}");
        }
        let given = json!({"verdict": "pass", "head": HEAD, "base": "1234567"});
        for summary in [
            format!("head: {newer}"),
            format!("base: {newer}"),
            format!("```json\n{{\"verdict\": \"pass\", \"head\": \"{newer}\"}}\n```"),
            format!("head: {newer}\nhead: {HEAD}\nVERDICT: PASS"),
        ] {
            let refused = first_read(&summary, Some(&given)).unwrap_err();
            assert!(
                refused.contains("names two commits"),
                "{summary:?}: {refused}"
            );
        }
        let twice = format!("head: {newer}\nhead: {HEAD}\nVERDICT: PASS");
        let refused = first_read(&twice, None).unwrap_err();
        assert!(refused.contains("names two commits"), "{refused}");
        let report =
            format!("Tests:\n```json\n{{\"tests\": 214}}\n```\nhead: {HEAD}\nVERDICT: PASS");
        assert!(first_read(&report, None).unwrap().pass);
        let claims =
            format!("```json\n{{\"head\": \"{newer}\"}}\n```\nhead: {HEAD}\nVERDICT: PASS");
        let refused = first_read(&claims, None).unwrap_err();
        assert!(refused.contains("names two commits"), "{refused}");
        let agreeing = format!("```json\n{pass}\n```\nhead: {}", &HEAD[..7]);
        let read = first_read(&agreeing, Some(&read_commits)).unwrap();
        assert_eq!(read.head, HEAD);
    }

    #[test]
    fn only_a_top_level_fenced_block_is_a_json_verdict() {
        let failing = json!({"head": HEAD, "findings": [{"title": "blocking issue", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]});
        let pass = r#"{"verdict": "pass"}"#;
        for example in [
            format!("Blocking issue found. Example result:\n    ```json\n    {pass}\n    ```"),
            format!("Example:\n \t```json\n {pass}\n \t```"),
            format!("Example:\n> ```json\n> {pass}\n> ```"),
            format!("```text\n```json\n{pass}\n```"),
            format!("Inline ```{pass}``` is no block."),
            format!("Blocking issue found.\n- Example of a pass:\n  ```json\n  {pass}\n  ```"),
            format!("Blocking issue found.\n1. Example:\n   ```json\n   {pass}\n   ```"),
        ] {
            assert!(first_read(&example, Some(&failing)).is_err(), "{example:?}");
        }
        let top = format!("Done.\n~~~JSON\n{pass}\n~~~");
        let follow_up = json!({"head": HEAD, "findings": [{"title": "nit", "blocking": false}]});
        assert!(first_read(&top, Some(&follow_up)).unwrap().pass);
        assert!(
            first_read(&top, Some(&failing))
                .unwrap_err()
                .contains("lists a blocking finding")
        );
        let unclosed = format!("Done.\n```json\n{pass}");
        assert!(first_read(&unclosed, Some(&follow_up)).unwrap().pass);
    }

    #[test]
    fn a_verdict_describes_each_blocking_finding() {
        let findings = json!([
            {"title": " Leaks  the\nhandle ", "path": "src/a.rs", "line": 7, "remedy": "close it"},
            {"severity": "medium", "issue": "Drops the tail", "path": "src/b.rs"},
            {"title": "", "summary": "Third finding"}
        ]);
        let data = json!({"verdict": "fail", "head": HEAD, "findings": findings});
        let read = Verdict::read(Some(&data)).unwrap();
        assert_eq!(read.findings, Some(3));
        assert_eq!(
            read.blocking_findings,
            [
                "Leaks the handle at src/a.rs:7 (remedy: close it)",
                "Drops the tail at src/b.rs",
                "Third finding"
            ]
        );
    }

    #[test]
    fn alternate_finding_shapes_are_described() {
        let findings = json!([
            {"summary": "Drops data", "file": "src/a.rs", "line": 7, "recommendation": "Keep it"},
            "A bare finding",
            {"file": "...", "line": 104, "blocking": true, "summary": "...", "failure_scenario": "..."}
        ]);
        // The shape alone: a reviewer's result is refused while its blockers cite nothing.
        let data = json!({"verdict": "fail", "head": HEAD, "findings": findings});
        let read = Verdict::read(Some(&data)).unwrap();
        assert_eq!(read.blocking, Some(3));
        assert_eq!(
            read.blocking_findings,
            [
                "Drops data at src/a.rs:7 (remedy: Keep it)",
                "A bare finding",
                "... at ...:104"
            ]
        );
    }

    #[test]
    fn empty_findings_make_the_review_unreadable() {
        for finding in [
            json!({}),
            json!(null),
            json!({"severity": "high", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}),
        ] {
            for verdict in ["pass", "fail"] {
                let data = json!({"verdict": verdict, "head": HEAD, "findings": [finding]});
                let error = first_read("", Some(&data)).unwrap_err();
                assert!(error.starts_with("its finding is unreadable: "));
                assert!(error.contains(&finding.to_string()));
            }
        }
        let listed = json!({"head": HEAD, "findings": [{}]});
        assert_eq!(
            first_read("VERDICT: FAIL", Some(&listed)).unwrap_err(),
            "its finding is unreadable: {}"
        );
    }

    /// The IDs Archon recorded for an earlier round's reviewer.
    fn earlier() -> BTreeSet<String> {
        ["agt_prior:1", "agt_prior:2"].map(String::from).into()
    }

    /// A test gap found on re-review is a follow-up and the reported fail stands.
    #[test]
    fn a_re_review_reads_a_new_test_gap_as_a_follow_up() {
        let gap = json!({"title": "No test for the timeout", "blocking": true, "category": " Test-Gap ", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        let data = json!({
            "verdict": "fail", "head": HEAD,
            "resolved_findings": ["agt_prior:1"], "findings": [gap]
        });
        let read = Verdict::read_result("VERDICT: FAIL", Some(&data), &earlier()).unwrap();
        assert!(!read.pass, "the explicit fail stands");
        assert_eq!((read.findings, read.blocking), (Some(1), Some(0)));
        assert!(!read.listed_findings[0].blocking);
        assert_eq!(read.listed_findings[0].category.as_deref(), Some(TEST_GAP));

        let continued = json!({"title": "Other", "blocking": false, "id": "agt_prior:2"});
        let data = json!({"verdict": "fail", "head": HEAD, "findings": [gap, continued]});
        let read = Verdict::read_result("", Some(&data), &earlier()).unwrap();
        assert!(!read.pass, "the explicit fail stands");
        assert_eq!(read.blocking, Some(0), "an earlier ID makes it a re-review");
    }

    /// A re-review that passes beside a new gap it marked blocking passes:
    /// the gap is reclassified before the pass is held to its findings.
    #[test]
    fn a_re_review_passes_beside_a_new_test_gap_marked_blocking() {
        let gap = json!({"title": "No test for the retry", "blocking": true, "category": "test-gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        let data = json!({
            "verdict": "pass", "head": HEAD,
            "resolved_findings": ["agt_prior:1"], "findings": [gap]
        });
        let read = Verdict::read_result("VERDICT: PASS", Some(&data), &earlier()).unwrap();
        assert!(read.pass);
        assert_eq!((read.findings, read.blocking), (Some(1), Some(0)));

        let summary = format!("```json\n{data}\n```");
        let read = Verdict::read_result(&summary, None, &earlier()).unwrap();
        assert!(read.pass, "the summary's JSON is reclassified too");
        assert!(
            first_read(&summary, None).is_err(),
            "a first read's gap blocks"
        );
    }

    /// A re-review's pass beside a real blocker is still refused, whether
    /// its verdict or the summary's JSON lists that blocker.
    #[test]
    fn a_re_review_pass_beside_a_real_blocker_is_disputed() {
        let gap = json!({"title": "No test for the retry", "blocking": true, "category": "test-gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        let defect = json!({"title": "Retry never stops", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        let data = json!({
            "verdict": "pass", "head": HEAD,
            "resolved_findings": ["agt_prior:1"], "findings": [gap, defect]
        });
        let error = Verdict::read_result("", Some(&data), &earlier()).unwrap_err();
        assert!(error.contains("lists a blocking finding"), "{error}");

        let clean = json!({
            "verdict": "pass", "head": HEAD,
            "resolved_findings": ["agt_prior:1"], "findings": [gap]
        });
        let listed = json!({"verdict": "pass", "head": HEAD, "findings": [gap, defect]});
        let summary = format!("```json\n{listed}\n```");
        let error = Verdict::read_result(&summary, Some(&clean), &earlier()).unwrap_err();
        assert!(error.contains("lists a blocking finding"), "{error}");
    }

    #[test]
    fn a_re_review_preserves_the_fail_with_only_new_gaps() {
        let gap = json!({"title": "No test for the retry", "blocking": true, "category": "test-gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        let follow_up = json!({"title": "Rename the helper", "blocking": false});
        let defect = json!({
            "title": "Retry never stops", "blocking": true,
            "failure_scenario": "a server that always answers 503 is retried forever",
            "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}
        });
        let fail = |findings: Value| {
            json!({
                "verdict": "fail", "head": HEAD,
                "resolved_findings": ["agt_prior:1"], "findings": findings
            })
        };
        let fenced = |findings: Value| {
            let data = json!({"verdict": "fail", "head": HEAD, "findings": findings});
            format!("```json\n{data}\n```")
        };
        let followed = fail(json!([follow_up]));
        let read =
            Verdict::read_result(&fenced(json!([gap])), Some(&followed), &earlier()).unwrap();
        assert!(!read.pass, "its own findings held follow-ups alone");

        let gapped = fail(json!([gap]));
        let refused = Verdict::read_result(&fenced(json!([defect])), Some(&gapped), &earlier());
        let refused = refused.unwrap_err();
        assert!(
            refused.starts_with(SUMMARY_ONLY_BLOCKER),
            "a real blocker: {refused}"
        );
        assert!(
            !Verdict::read_result("", Some(&gapped), &earlier())
                .unwrap()
                .pass
        );
    }

    /// A wrapped summary's inner JSON that answers an earlier ID makes a
    /// re-review: its new gap disputes no pass.
    #[test]
    fn a_wrapped_summary_s_earlier_id_makes_a_re_review() {
        let gap = json!({"title": "No test for the retry", "blocking": true, "category": "test-gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        let inner = json!({
            "verdict": "pass", "head": HEAD,
            "resolved_findings": ["agt_prior:1"], "findings": [gap]
        });
        let wrapper = json!({
            "summary": format!("```json\n{inner}\n```"),
            "structured": {"verdict": "pass", "head": HEAD, "findings": []}
        });
        let summary = wrapper.to_string();
        let read = Verdict::read_result(&summary, None, &earlier()).unwrap();
        assert!(read.pass);
        assert!(
            first_read(&summary, None).is_err(),
            "a first read's gap blocks"
        );
    }

    /// A first read's gap blocks, as does a re-review's defect or an earlier
    /// ID it still lists, whatever category it gives that.
    #[test]
    fn a_defect_or_a_first_reads_test_gap_still_blocks() {
        let gap = json!({"title": "No test for the timeout", "blocking": true, "category": "test-gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        let data = json!({"verdict": "fail", "head": HEAD, "findings": [gap]});
        let read = Verdict::read_result("", Some(&data), &earlier()).unwrap();
        assert!(!read.pass, "the whole read judges the tests");
        assert_eq!(read.blocking, Some(1));

        let defect = json!({
            "title": "Lock released twice", "blocking": true, "category": "defect",
            "failure_scenario": "two concurrent writers panic on the second unlock",
            "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}
        });
        let data = json!({
            "verdict": "fail", "head": HEAD,
            "resolved_findings": ["agt_prior:1"], "findings": [gap, defect]
        });
        let read = Verdict::read_result("", Some(&data), &earlier()).unwrap();
        assert!(!read.pass, "a defect blocks");
        assert_eq!(
            read.blocking_findings,
            [
                "Lock released twice (citation: the request; probe: {\"command\":\"cargo test\",\"expected\":\"ok\",\"observed\":\"FAILED\"})"
            ]
        );

        let open = json!({"title": "Still untested", "blocking": true, "category": "test-gap", "id": "agt_prior:1", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        let data = json!({"verdict": "fail", "head": HEAD, "findings": [open]});
        let read = Verdict::read_result("", Some(&data), &earlier()).unwrap();
        assert!(!read.pass, "an open earlier ID blocks");
        assert_eq!(read.blocking, Some(1));
    }

    /// A later round's new blocker without a `failure_scenario` is refused, so
    /// it counts for no round; an open earlier ID or a first read still blocks.
    #[test]
    fn a_re_reviews_vague_new_blocker_is_refused_but_an_open_finding_blocks() {
        let vague = json!({"title": "Consider the error path", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        let data = json!({
            "verdict": "fail", "head": HEAD,
            "resolved_findings": ["agt_prior:1"], "findings": [vague]
        });
        let refused = Verdict::read_result("", Some(&data), &earlier()).unwrap_err();
        assert!(refused.starts_with(VAGUE_BLOCKER_REFUSAL), "{refused}");
        assert!(refused.contains("Consider the error path"), "{refused}");

        let first = json!({"verdict": "fail", "head": HEAD, "findings": [vague]});
        let read = first_read("", Some(&first)).unwrap();
        assert_eq!(read.blocking, Some(1), "a first read needs no scenario");

        let open = json!({"title": "Still racy", "blocking": true, "id": "agt_prior:1", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        let data = json!({"verdict": "fail", "head": HEAD, "findings": [open, {
            "title": "Nit", "blocking": false
        }]});
        let read = Verdict::read_result("", Some(&data), &earlier()).unwrap();
        assert_eq!(
            read.blocking,
            Some(1),
            "an open earlier finding blocks unchanged"
        );
    }

    /// A fail hands on every proven blocker it states: one only its summary's JSON lists
    /// joins those its structured findings hold, once by ID or wording; an unproven one
    /// follows up. First rounds and re-reviews alike.
    #[test]
    fn a_summary_only_blocker_joins_the_structured_ones() {
        let probe = json!({"command": "cargo test", "expected": "ok", "observed": "FAILED"});
        let lost = json!({"title": "Drops the tail", "blocking": true, "probe": probe,
            "citation": "keep every line", "failure_scenario": "a 3-line file keeps 2"});
        let racy = json!({"title": "Racy", "blocking": true, "citation": "no lost updates",
            "probe": probe});
        let unproven = json!({"title": "Maybe slow", "blocking": true});
        let fenced = |findings: Value| {
            let data = json!({"verdict": "fail", "head": HEAD, "findings": findings});
            format!("```json\n{data}\n```")
        };
        let structured = json!({"verdict": "fail", "head": HEAD, "findings": [racy]});
        let summary = fenced(json!([racy, lost, unproven]));
        let read = first_read(&summary, Some(&structured)).unwrap();
        let described = |finding: &Value| ReviewFinding::from_value(finding).description;
        assert!(!read.pass, "{summary}");
        assert_eq!(read.blocking_findings, [described(&racy), described(&lost)]);
        assert_eq!((read.findings, read.blocking), (Some(3), Some(2)));
        let slow = &read.listed_findings[2];
        assert_eq!(
            (slow.description.as_str(), slow.blocking),
            ("Maybe slow", false)
        );

        // A wrapped summary's unreadable entry is no finding; its real blocker joins once.
        let wrapper = json!({"summary": fenced(json!([null, lost])), "structured": structured});
        let read = first_read(&wrapper.to_string(), None).unwrap();
        assert_eq!(read.blocking_findings, [described(&racy), described(&lost)]);
        assert_eq!(read.findings, Some(2), "{read:?}");

        let upheld = json!({"title": "Still racy", "id": "agt_prior:1", "blocking": true,
            "citation": "no lost updates"});
        let reworded = json!({"title": "Racy, reworded", "id": "agt_prior:1",
            "blocking": true, "citation": "no lost updates"});
        let structured = json!({"verdict": "fail", "head": HEAD, "findings": [upheld]});
        let summary = fenced(json!([reworded, lost]));
        let read = Verdict::read_result(&summary, Some(&structured), &earlier()).unwrap();
        assert_eq!(
            read.blocking_findings,
            [described(&upheld), described(&lost)]
        );
        assert_eq!(read.listed_findings[0].id.as_deref(), Some("agt_prior:1"));
        assert_eq!(
            read.listed_findings[1].id, None,
            "a new blocker takes a new ID"
        );

        // A summary blocker proven under a listed advisory's ID replaces it, proof and all.
        let mut proven = lost.clone();
        proven["id"] = json!("agt_prior:1");
        let advisory = json!({"title": "Maybe drops data", "id": "agt_prior:1", "blocking": false});
        let structured = json!({"verdict": "fail", "head": HEAD, "findings": [racy, advisory]});
        let read = first_read(&fenced(json!([proven])), Some(&structured)).unwrap();
        assert_eq!(
            read.blocking_findings,
            [described(&racy), described(&proven)]
        );
        let held = &read.listed_findings[1];
        assert_eq!(
            (held.id.as_deref(), held.cited),
            (Some("agt_prior:1"), true)
        );
        assert_eq!(read.findings, Some(2), "{read:?}");

        // A wording match takes the ID only the summary gives, so it cannot resolve.
        let unnamed = json!({"verdict": "fail", "head": HEAD, "findings": [lost],
            "resolved_findings": ["agt_prior:1"]});
        let read = Verdict::read_result(&fenced(json!([proven])), Some(&unnamed), &earlier());
        let read = read.unwrap();
        assert_eq!(read.listed_findings.len(), 1, "{read:?}");
        assert_eq!(read.listed_findings[0].id.as_deref(), Some("agt_prior:1"));
        assert!(read.resolved_findings.is_empty(), "{read:?}");

        // Distinct IDs sharing a wording stay two findings.
        let mut other = proven.clone();
        other["id"] = json!("agt_prior:2");
        let named = json!({"verdict": "fail", "head": HEAD, "findings": [proven],
            "resolved_findings": ["agt_prior:2"]});
        let read = Verdict::read_result(&fenced(json!([other])), Some(&named), &earlier());
        let read = read.unwrap();
        assert_eq!(read.listed_findings.len(), 2, "{read:?}");
        assert!(read.resolved_findings.is_empty(), "{read:?}");

        // A named summary blocker that is a listed advisory by ID and an unnamed listed
        // blocker by wording is one finding, whichever is listed first.
        for findings in [json!([lost, advisory]), json!([advisory, lost])] {
            let both = json!({"verdict": "fail", "head": HEAD, "findings": findings});
            let read = first_read(&fenced(json!([proven])), Some(&both)).unwrap();
            assert_eq!(read.listed_findings.len(), 1, "{read:?}");
            assert_eq!(read.listed_findings[0].id.as_deref(), Some("agt_prior:1"));
            assert_eq!(read.blocking_findings, [described(&lost)], "{read:?}");
            assert_eq!((read.findings, read.blocking), (Some(1), Some(1)));
        }

        // An ID the summary holds open is not also resolved by the structured result.
        let split = json!({"verdict": "fail", "head": HEAD, "findings": [lost],
            "resolved_findings": ["agt_prior:1", "agt_prior:2"]});
        let read = Verdict::read_result(&summary, Some(&split), &earlier()).unwrap();
        assert_eq!(read.resolved_findings, ["agt_prior:2"], "{read:?}");
        assert_eq!(
            read.blocking_findings,
            [described(&lost), described(&reworded)]
        );
    }

    /// A new blocker blocks only with a citation and a full probe; one lacking either is a
    /// follow-up, and only a finding too malformed to describe is refused.
    #[test]
    fn only_a_cited_and_probed_blocker_blocks() {
        let fail = |finding: Value| json!({"verdict": "fail", "head": HEAD, "findings": [finding]});
        let probe = json!({"command": "curl -i /x", "expected": "404", "observed": "400"});
        let unproven = [
            json!({"title": "Should return 404", "blocking": true, "failure_scenario": "GET /x gives 400", "probe": probe}),
            json!({"title": "Should return 404", "blocking": true, "citation": {"quote": " ", "path": "docs/api.md"}, "probe": probe}),
            json!({"title": "Should return 404", "blocking": true, "citation": "unknown ids answer 404", "probe": "curl -i /x"}),
            json!({"title": "Should return 404", "blocking": true, "citation": "unknown ids answer 404", "probe": {"command": "curl -i /x"}}),
            json!({"title": "Empty input panics", "blocking": true, "evidence": "test parse_empty: index out of bounds", "probe": probe}),
        ];
        for finding in unproven {
            let read = first_read("", Some(&fail(finding.clone()))).unwrap();
            assert_eq!((read.pass, read.blocking), (false, Some(0)), "{finding}");
        }
        let bare = first_read("", Some(&fail(json!("A bare blocker")))).unwrap();
        assert_eq!(
            (bare.pass, bare.blocking),
            (false, Some(0)),
            "text is a follow-up"
        );
        assert_eq!(bare.listed_findings[0].description, "A bare blocker");
        let unreadable = json!({"blocking": true, "severity": "high"});
        let refused = first_read("", Some(&fail(unreadable))).unwrap_err();
        assert!(refused.contains("unreadable"), "{refused}");
        let cited = [
            json!({"title": "Should return 404", "blocking": true, "citation": "\"unknown ids answer 404\"", "probe": probe}),
            json!({"title": "Should return 404", "blocking": true, "probe": probe,
                "citation": {"quote": "unknown ids answer 404", "path": "docs/api.md:12"}}),
        ];
        let carried = [
            "Should return 404 (citation: \"unknown ids answer 404\"; probe: {\"command\":\"curl -i /x\",\"expected\":\"404\",\"observed\":\"400\"})",
            "Should return 404 (citation: docs/api.md:12: unknown ids answer 404; probe: {\"command\":\"curl -i /x\",\"expected\":\"404\",\"observed\":\"400\"})",
        ];
        for (finding, line) in cited.into_iter().zip(carried) {
            let read = first_read("", Some(&fail(finding.clone()))).unwrap();
            assert_eq!((read.pass, read.blocking), (false, Some(1)), "{finding}");
            assert_eq!(read.blocking_findings, [line], "its handoff line cites it");
        }
        let follow_up = json!({"title": "Rename it", "blocking": false});
        let read = first_read("", Some(&fail(follow_up))).unwrap();
        assert_eq!(read.blocking, Some(0), "a follow-up cites nothing");
    }

    #[test]
    fn inspection_can_prove_a_blocker_under_a_contract_that_allows_it() {
        let data = |finding| json!({"verdict": "fail", "head": HEAD, "findings": [finding]});
        let finding = json!({
            "title": "A caller can no longer pass a null value",
            "blocking": true,
            "citation": {"path": "docs/api.md:9", "quote": "The filter accepts a string or null."},
            "evidence": {"path": "src/filter.rs", "line": 12, "quote": "pub fn filter(value: &str)"}
        });
        let legacy = first_read("", Some(&data(finding.clone()))).unwrap();
        assert_eq!((legacy.pass, legacy.blocking), (false, Some(0)));
        let earlier = BTreeSet::new();
        let rounds = PriorRounds {
            admits_inspection: true,
            ..PriorRounds::default()
        };
        let current = |finding| {
            Verdict::read_result_settling("", Some(&data(finding)), (&earlier, &rounds), &earlier)
                .unwrap()
        };
        let verdict = current(finding.clone());
        assert_eq!((verdict.pass, verdict.blocking), (false, Some(1)));
        let description = &verdict.blocking_findings[0];
        assert!(has_recorded_inspection(description), "{description}");
        assert!(description.contains("src/filter.rs"));
        assert_eq!(
            recorded_citation(description).as_deref(),
            Some("docs/api.md:9: The filter accepts a string or null.")
        );
        for (path, value) in [
            ("/citation", json!(" ")),
            ("/evidence", json!("There is a bug")),
            ("/evidence/path", json!(" ")),
            ("/evidence/line", json!(0)),
            ("/evidence/quote", json!(" ")),
        ] {
            let mut incomplete = finding.clone();
            *incomplete.pointer_mut(path).unwrap() = value;
            let read = current(incomplete);
            assert_eq!((read.pass, read.blocking), (false, Some(0)), "{path}");
        }
    }

    /// An unproven blocker is a follow-up before any refusal: a pass beside one stands, and
    /// a later round's needs no failure scenario; a probed defect in the summary keeps a fail.
    #[test]
    fn an_unproven_blocker_is_demoted_before_any_refusal() {
        let unproven = json!({"title": "Wrong exit status", "blocking": true, "citation": "empty input exits 0"});
        let verdict = |word: &str, finding: &Value| json!({"verdict": word, "head": HEAD, "findings": [finding.clone()]});
        let read = first_read("", Some(&verdict("pass", &unproven))).unwrap();
        assert_eq!((read.pass, read.blocking), (true, Some(0)));
        let later = PriorRounds {
            after_a_fail: true,
            ..PriorRounds::default()
        };
        let none = BTreeSet::new();
        let data = verdict("fail", &unproven);
        let read = Verdict::read_result_settling("", Some(&data), (&none, &later), &none).unwrap();
        assert_eq!((read.pass, read.blocking), (false, Some(0)), "a follow-up");
        let defect = json!({"title": "Wrong value", "citation": "emit 1",
            "probe": {"command": "printf 2", "expected": "1", "observed": "2"}});
        let notes = json!({"findings": [defect]}).to_string();
        let refused = first_read(&notes, Some(&verdict("fail", &unproven))).unwrap_err();
        assert!(refused.starts_with(SUMMARY_ONLY_BLOCKER), "{refused}");
        let copied = json!({"findings": [unproven.clone()]}).to_string();
        let read = first_read(&copied, Some(&verdict("fail", &unproven))).unwrap();
        assert!(!read.pass);
        assert_eq!(read.findings, Some(1), "the repeated follow-up stays one");
    }

    /// A later read is told apart from a first before its pass is checked, so an unproven
    /// blocker beside a new test gap passes; a pass settles the blockers it resolves beside one.
    #[test]
    fn an_unproven_blocker_neither_hides_a_later_round_nor_unsettles_a_delta_pass() {
        let probe = json!({"command": "t", "expected": "red", "observed": "green"});
        let unproven = json!({"title": "Consider another case", "blocking": true});
        let gap = json!({"title": "Test gap", "category": "test-gap", "blocking": true,
            "citation": "reject zero", "probe": probe});
        let pass = json!({"verdict": "pass", "head": HEAD, "findings": [unproven, gap]});
        let later = PriorRounds {
            after_a_fail: true,
            ..PriorRounds::default()
        };
        let none = BTreeSet::new();
        let read = Verdict::read_result_settling("", Some(&pass), (&none, &later), &none);
        assert_eq!(read.map(|r| (r.pass, r.blocking)), Ok((true, Some(0))));

        let open: BTreeSet<String> = ["agt_old:1".to_owned()].into();
        let rounds = PriorRounds {
            after_a_fail: true,
            blockers: open.clone(),
            ..PriorRounds::default()
        };
        let delta = json!({"verdict": "pass", "head": HEAD, "resolved_findings": ["agt_old:1"],
            "findings": [{"title": "Follow up", "blocking": true}]});
        let prose = "Verdict: PASS. The blocker was fixed.";
        let read = Verdict::read_result_settling(prose, Some(&delta), (&open, &rounds), &open);
        assert_eq!(read.map(|r| (r.pass, r.blocking)), Ok((true, Some(0))));
    }

    /// A later fail whose structured blockers are all new test gaps, and whose summary's
    /// JSON lists a proven defect, is refused for restatement: the defect is never dropped.
    #[test]
    fn a_later_fail_listing_its_defect_only_in_the_summary_is_restated() {
        let probe = json!({"command": "t", "expected": "red", "observed": "green"});
        let gap = json!({"title": "Test gap", "category": "test-gap", "blocking": true,
            "citation": "reject zero", "probe": probe});
        let defect = json!({"title": "Zero accepted", "citation": "reject zero", "probe": probe,
            "failure_scenario": "0 is stored"});
        let fail = json!({"verdict": "fail", "head": HEAD, "findings": [gap]});
        let marked = json!({"verdict": "fail", "findings": [{"blocking": true, "title": "x",
            "citation": "reject zero", "probe": probe, "failure_scenario": "0 is stored"}]});
        let (none, after) = (
            BTreeSet::new(),
            PriorRounds {
                after_a_fail: true,
                ..PriorRounds::default()
            },
        );
        let summary = format!("{marked}\nVERDICT: FAIL");
        let read = Verdict::read_result_settling(&summary, Some(&fail), (&none, &after), &none);
        assert!(
            read.unwrap_err().starts_with(SUMMARY_ONLY_BLOCKER),
            "a marked one too"
        );
        let summary = format!(
            "{}\nVERDICT: FAIL",
            json!({"verdict": "fail", "findings": [defect]})
        );
        let later = PriorRounds {
            after_a_fail: true,
            ..PriorRounds::default()
        };
        let none = BTreeSet::new();
        let read = Verdict::read_result_settling(&summary, Some(&fail), (&none, &later), &none);
        let refused = read.unwrap_err();
        assert!(refused.starts_with(SUMMARY_ONLY_BLOCKER), "{refused}");
        let read = Verdict::read_result_settling("", Some(&fail), (&none, &later), &none);
        assert_eq!(read.map(|r| (r.pass, r.blocking)), Ok((false, Some(0))));
    }

    /// A lead issued its contract before probes keeps its rule (A10): a cited or evidenced
    /// blocker without a probe still fails, and one with neither is refused.
    #[test]
    fn a_contract_issued_before_probes_keeps_its_blockers() {
        let legacy = PriorRounds {
            issued_before_probes: true,
            ..PriorRounds::default()
        };
        let none = BTreeSet::new();
        let read = |finding: Value| {
            let data = json!({"verdict": "fail", "head": HEAD, "findings": [finding]});
            Verdict::read_result_settling("", Some(&data), (&none, &legacy), &none)
        };
        let evidenced =
            json!({"title": "Zero accepted", "blocking": true, "evidence": "test_zero failed"});
        let read_fail = read(evidenced).unwrap();
        assert_eq!((read_fail.pass, read_fail.blocking), (false, Some(1)));
        let cited = json!({"title": "Zero accepted", "blocking": true, "citation": "Reject zero"});
        assert!(!read(cited).unwrap().pass);
        let refused = read(json!({"title": "Zero accepted", "blocking": true})).unwrap_err();
        assert!(refused.starts_with(UNCITED_BLOCKER_REFUSAL), "{refused}");
    }

    /// A cited blocker without a probe is recorded as a follow-up beside the fail.
    #[test]
    fn a_blocker_without_a_rerunnable_probe_is_a_follow_up() {
        let unprobed = [
            json!({"title": "Should return 404", "blocking": true, "citation": "unknown ids answer 404"}),
            json!({"title": "Should return 404", "blocking": true, "citation": "unknown ids answer 404", "probe": " "}),
            json!({"title": "Should return 404", "blocking": true, "citation": "unknown ids answer 404", "probe": {"expected": "404"}}),
            json!({"title": "Should return 404", "severity": "critical", "evidence": "a failing test"}),
        ];
        let fail =
            |findings: Vec<Value>| json!({"verdict": "fail", "head": HEAD, "findings": findings});
        for finding in &unprobed {
            let read = first_read("", Some(&fail(vec![finding.clone()]))).unwrap();
            assert!(!read.pass, "the explicit fail stands: {finding}");
            assert_eq!(
                (read.findings, read.blocking),
                (Some(1), Some(0)),
                "{finding}"
            );
            assert!(
                !read.listed_findings[0].blocking,
                "recorded as a follow-up: {finding}"
            );
        }
        let probed = json!({"title": "Drops the tail", "blocking": true, "citation": "keep every line",
            "probe": {"command": "printf 'a  b\\n' | tool", "expected": "a  b\n", "observed": "a"}});
        let read = first_read("", Some(&fail(vec![unprobed[0].clone(), probed]))).unwrap();
        assert!(!read.pass, "a probed blocker still fails the change");
        assert_eq!(read.blocking, Some(1));
        assert_eq!(
            read.blocking_findings,
            [
                "Drops the tail (citation: keep every line; probe: {\"command\":\"printf 'a  b\\\\n' | tool\",\"expected\":\"a  b\\n\",\"observed\":\"a\"})"
            ]
        );
        assert!(
            !read.listed_findings[0].blocking,
            "the unprobed one is a follow-up"
        );
        let summary = format!("VERDICT: FAIL\nhead: {HEAD}");
        let lines = json!({"findings": [unprobed[0].clone()]});
        assert!(
            !first_read(&summary, Some(&lines)).unwrap().pass,
            "a verdict line alike"
        );
    }

    /// An earlier finding a re-review upholds stays open without a probe of its own.
    #[test]
    fn an_upheld_earlier_finding_needs_no_new_probe() {
        let upheld = json!({"verdict": "fail", "head": HEAD, "findings": [
            {"title": "Still racy", "blocking": true, "id": "agt_prior:1", "citation": "no lost updates"}]});
        let read = Verdict::read_result("", Some(&upheld), &earlier()).unwrap();
        assert_eq!((read.pass, read.blocking), (false, Some(1)));
        let unclaimed = json!({"verdict": "fail", "head": HEAD, "findings": [
            {"title": "Still racy", "blocking": true, "id": "agt_other:1", "citation": "no lost updates",
             "failure_scenario": "two writers lose one update"}]});
        let read = Verdict::read_result("", Some(&unclaimed), &earlier()).unwrap();
        assert!(!read.pass);
        assert_eq!(read.blocking, Some(0), "an unknown ID reopens nothing");
    }

    /// Only the listing Archon records as continuing an earlier finding upholds it: a
    /// second finding under the same ID is new, and follows up without its own probe.
    #[test]
    fn a_finding_that_repeats_an_upheld_id_needs_its_own_probe() {
        let still = json!({"title": "Still racy", "blocking": true, "id": "agt_prior:1",
            "citation": "no lost updates"});
        let unrelated = json!({"title": "UNRELATED NEW DEFECT", "blocking": true,
            "id": "agt_prior:1", "citation": "a different rule", "failure_scenario": "it panics"});
        let twice = json!({"verdict": "fail", "head": HEAD, "findings": [still, unrelated]});
        let same = json!({"verdict": "fail", "head": HEAD, "findings": [still, still]});
        for fail in [&twice, &same] {
            for (summary, structured) in [(String::new(), Some(fail)), (fail.to_string(), None)] {
                let read = Verdict::read_result(&summary, structured, &earlier()).unwrap();
                assert_eq!((read.pass, read.blocking), (false, Some(1)), "{summary}");
                let upheld = ["Still racy (citation: no lost updates)".to_owned()];
                assert_eq!(read.blocking_findings, upheld, "{summary}");
                assert!(!read.listed_findings[1].blocking, "the repeat follows up");
            }
        }
        // A pass beside the repeat alone stands, read live as the gate reads it.
        let settled = json!({"title": "Was racy", "blocking": false, "id": "agt_prior:1"});
        let pass = json!({"verdict": "pass", "head": HEAD, "findings": [settled, unrelated]});
        let disputed = json!({"verdict": "pass", "head": HEAD, "findings": [still, unrelated]});
        let rounds = PriorRounds {
            blockers: earlier(),
            ..PriorRounds::default()
        };
        let (ids, none) = (earlier(), BTreeSet::new());
        let before = (&ids, &rounds);
        for (summary, structured) in [(String::new(), Some(&pass)), (pass.to_string(), None)] {
            let read = Verdict::read_result_settling(&summary, structured, before, &none);
            assert_eq!(read.map(|read| read.pass), Ok(true), "{summary}");
        }
        assert!(!pass_with_open_blockers("", &pass, before));
        assert!(could_settle_as_read("", &pass, before));
        for (summary, structured) in [
            (String::new(), Some(&disputed)),
            (disputed.to_string(), None),
        ] {
            let read = Verdict::read_result_settling(&summary, structured, before, &none);
            assert!(read.is_err(), "the upheld finding still blocks: {summary}");
        }
        assert!(pass_with_open_blockers("", &disputed, before));
    }

    /// A re-review that upholds an earlier blocker by ID and citation alone keeps the probe
    /// recorded for it, so the lead's next handoff still carries a command to rerun.
    #[test]
    fn an_upheld_finding_keeps_its_recorded_probe() {
        let probe = json!({"command": "cargo test -p x \"a (b)\"", "expected": "ok",
            "observed": "probe: {FAILED})"});
        let first = json!({"verdict": "fail", "head": HEAD, "findings": [
            {"title": "Racy (probe: see below)", "blocking": true,
             "citation": "no lost updates", "probe": probe}]});
        let recorded = first_read("", Some(&first))
            .unwrap()
            .blocking_findings
            .remove(0);
        assert_eq!(recorded_probe(&recorded), Some(probe.clone()), "{recorded}");
        assert_eq!(recorded_probe("Racy (citation: no lost updates)"), None);
        let partial = "Racy (probe: {\"command\":\"x\",\"expected\":\"\",\"observed\":\"y\"})";
        assert_eq!(recorded_probe(partial), None, "no full probe");

        let rounds = PriorRounds {
            blockers: earlier(),
            probes: [("agt_prior:1".to_owned(), probe.clone())].into(),
            ..PriorRounds::default()
        };
        let own = json!({"command": "make probe", "expected": "0", "observed": "1"});
        let upheld = json!({"title": "Still racy", "blocking": true, "id": "agt_prior:1",
            "citation": "no lost updates"});
        let repeat = json!({"title": "Racy elsewhere", "blocking": true, "id": "agt_prior:1",
            "citation": "no lost updates", "probe": own});
        let bare =
            json!({"title": "Slow", "blocking": true, "id": "agt_prior:2", "citation": "fast"});
        let fail = json!({"verdict": "fail", "head": HEAD, "findings": [upheld, repeat, bare]});
        let (ids, none) = (earlier(), BTreeSet::new());
        for (summary, structured) in [(String::new(), Some(&fail)), (fail.to_string(), None)] {
            let read = Verdict::read_result_settling(&summary, structured, (&ids, &rounds), &none);
            let read = read.unwrap();
            let kept = format!("Still racy (citation: no lost updates; probe: {probe})");
            let own = format!("Racy elsewhere (citation: no lost updates; probe: {own})");
            let listed = [kept, own, "Slow (citation: fast)".to_owned()];
            assert_eq!(read.blocking_findings, listed, "{summary}");
            assert_eq!(
                recorded_probe(&read.blocking_findings[0]),
                Some(probe.clone())
            );
        }
        // A probe of its own replaces the recorded one.
        let mut reprobed = upheld.clone();
        reprobed["probe"] = own.clone();
        let fail = json!({"verdict": "fail", "head": HEAD, "findings": [reprobed]});
        let read = Verdict::read_result_settling("", Some(&fail), (&ids, &rounds), &none);
        let read = read.unwrap().blocking_findings.remove(0);
        assert_eq!(recorded_probe(&read), Some(own), "{read}");
    }

    /// The request citation a recorded description rests on reads back beside its probe,
    /// and none when it rests on evidence: a re-review on evidence alone cannot replace it.
    #[test]
    fn a_recorded_description_gives_back_its_citation() {
        let probe = json!({"command": "cargo test (citation: x)", "expected": "ok",
            "observed": "FAILED"});
        let cited = json!({"verdict": "fail", "head": HEAD, "findings": [
            {"title": "Racy", "path": "src/a.rs", "remedy": "lock it", "blocking": true,
             "citation": {"path": "docs/spec.md", "quote": "no lost updates"}, "probe": probe}]});
        let recorded = first_read("", Some(&cited))
            .unwrap()
            .blocking_findings
            .remove(0);
        let quoted = Some("docs/spec.md: no lost updates".to_owned());
        assert_eq!(recorded_citation(&recorded), quoted, "{recorded}");
        assert_eq!(recorded_probe(&recorded), Some(probe.clone()), "{recorded}");
        let evidence = format!("Racy (evidence: line 9; probe: {probe})");
        assert_eq!(
            recorded_citation(&evidence),
            None,
            "evidence is no citation"
        );
        assert_eq!(recorded_citation("Racy (probe: none)"), None);
        assert_eq!(
            recorded_citation("Racy (citation: the request)").as_deref(),
            Some("the request")
        );
        assert_eq!(recorded_citation("Racy (remedy: cite it)"), None);
    }

    /// A finding the lead disputed is upheld only with a citation, or withdrawn.
    #[test]
    fn a_disputed_finding_is_upheld_with_a_citation_or_withdrawn() {
        let upheld = |extra: Value| {
            let mut finding =
                json!({"title": "Should return 404", "blocking": true, "id": "agt_prior:1"});
            finding
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({"verdict": "fail", "head": HEAD, "findings": [finding]})
        };
        let refused = Verdict::read_result("", Some(&upheld(json!({}))), &earlier()).unwrap_err();
        assert!(refused.starts_with(UNCITED_BLOCKER_REFUSAL), "{refused}");
        let cited = upheld(json!({"citation": "docs/api.md:12: unknown ids answer 404"}));
        let read = Verdict::read_result("", Some(&cited), &earlier()).unwrap();
        assert_eq!(
            (read.pass, read.blocking),
            (false, Some(1)),
            "upheld, it blocks"
        );
        let withdrawn = json!({"verdict": "pass", "head": HEAD, "findings": [],
            "resolved_findings": [{"id": "agt_prior:1", "status": "withdrawn"}]});
        let read = Verdict::read_result("", Some(&withdrawn), &earlier()).unwrap();
        assert!(
            read.pass && read.resolved_findings == ["agt_prior:1"],
            "{read:?}"
        );
    }

    /// A vague new blocker beside a stated failure or an open earlier ID keeps
    /// the whole fail, so no concrete defect is discarded with it.
    #[test]
    fn a_vague_blocker_beside_a_standing_one_keeps_the_fail() {
        let vague = json!({"title": "Consider the error path", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        let crash = json!({
            "title": "Empty input panics", "blocking": true,
            "failure_scenario": "parse(\"\") panics on an index out of bounds",
            "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}
        });
        let open = json!({"title": "Still racy", "blocking": true, "id": "agt_prior:1", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        for standing in [crash, open] {
            let data = json!({
                "verdict": "fail", "head": HEAD,
                "resolved_findings": ["agt_prior:2"], "findings": [vague, standing]
            });
            let read = Verdict::read_result("", Some(&data), &earlier()).unwrap();
            assert!(!read.pass, "{data}");
            assert_eq!(read.blocking, Some(2), "both blockers stand: {data}");
        }
    }

    /// A review delegated after a fail was read is a later one even when it
    /// answers no earlier ID: its vague new blocker is refused all the same.
    #[test]
    fn a_later_review_that_answers_no_earlier_id_still_needs_a_scenario() {
        let data = json!({"verdict": "fail", "head": HEAD, "findings": [
            {"title": "Consider the error path", "blocking": true, "id": "mine:1", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
        ]});
        let after_a_fail = PriorRounds {
            after_a_fail: true,
            failed_heads: [HEAD.to_owned()].into(),
            blockers: earlier(),
            ..PriorRounds::default()
        };
        let read = |rounds: &PriorRounds| {
            Verdict::read_result_settling("", Some(&data), (&earlier(), rounds), &BTreeSet::new())
        };
        let refused = read(&after_a_fail).unwrap_err();
        assert!(refused.starts_with(VAGUE_BLOCKER_REFUSAL), "{refused}");
        let first = read(&PriorRounds::default()).unwrap();
        assert_eq!(first.blocking, Some(1), "a first review needs no scenario");
    }

    /// A later read's new test gap follows up whether or not it answers an
    /// earlier ID, so leaving the IDs out makes a later round no stricter.
    #[test]
    fn a_later_read_that_answers_no_earlier_id_follows_up_its_new_test_gaps() {
        let data = json!({"verdict": "fail", "head": HEAD, "findings": [
            {"title": "No test for the timeout", "blocking": true, "category": "test-gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
        ]});
        let after_a_fail = PriorRounds {
            after_a_fail: true,
            failed_heads: BTreeSet::new(),
            blockers: earlier(),
            ..PriorRounds::default()
        };
        let read = |rounds: &PriorRounds| {
            Verdict::read_result_settling("", Some(&data), (&earlier(), rounds), &BTreeSet::new())
        };
        let later = read(&after_a_fail).unwrap();
        assert!(!later.pass && later.blocking == Some(0), "{later:?}");
        let first = read(&PriorRounds::default()).unwrap();
        assert!(
            !first.pass && first.blocking == Some(1),
            "a first read's gap blocks"
        );
    }

    /// A later test gap that states a concrete failure is a defect: it blocks.
    #[test]
    fn a_later_test_gap_with_a_failure_scenario_still_blocks() {
        let data = json!({"verdict": "fail", "head": HEAD, "findings": [{
            "title": "No test for the timeout", "blocking": true, "category": "test-gap",
            "failure_scenario": "a server that never answers hangs the client forever",
            "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"},
        }]});
        let after_a_fail = PriorRounds {
            after_a_fail: true,
            failed_heads: BTreeSet::new(),
            blockers: earlier(),
            ..PriorRounds::default()
        };
        let open = BTreeSet::new();
        let read =
            Verdict::read_result_settling("", Some(&data), (&earlier(), &after_a_fail), &open);
        let read = read.unwrap();
        assert!(!read.pass && read.blocking == Some(1), "{read:?}");
    }

    /// Parallel reads of one head are one round: a fail recorded on that head
    /// asks no scenario of its peer, while a fail on another head does.
    #[test]
    fn a_parallel_read_of_the_failed_head_is_no_later_round() {
        let data = json!({"verdict": "fail", "head": HEAD, "findings": [
            {"title": "Drops the tail", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
        ]});
        let peer = PriorRounds {
            after_a_fail: false,
            failed_heads: [HEAD[..8].to_owned()].into(),
            blockers: earlier(),
            ..PriorRounds::default()
        };
        let read = |rounds: &PriorRounds| {
            Verdict::read_result_settling("", Some(&data), (&earlier(), rounds), &BTreeSet::new())
        };
        assert_eq!(read(&peer).unwrap().blocking, Some(1), "one round");
        let fixed = PriorRounds {
            after_a_fail: false,
            failed_heads: ["0123456789abcdef".to_owned()].into(),
            blockers: earlier(),
            ..PriorRounds::default()
        };
        assert!(fixed.precede(HEAD) && !peer.precede(HEAD));
        let refused = read(&fixed).unwrap_err();
        assert!(refused.starts_with(VAGUE_BLOCKER_REFUSAL), "{refused}");
    }

    /// A reviewer that says it could not run gives no verdict, pass or fail,
    /// and says why; any other word in `verdict` is read as before.
    #[test]
    fn a_reviewer_that_could_not_run_gives_no_verdict() {
        let unable = json!({
            "verdict": "Unable", "head": HEAD,
            "reason": "bwrap: Can't mount proc\non /newroot/proc"
        });
        let refused = Verdict::read_result("", Some(&unable), &earlier()).unwrap_err();
        assert!(refused.starts_with(UNABLE_REFUSAL), "{refused}");
        assert!(
            refused.contains("bwrap: Can't mount proc on /newroot/proc"),
            "{refused}"
        );
        let fenced = format!("```json\n{}\n```", json!({"verdict": "unable"}));
        let refused = first_read(&fenced, None).unwrap_err();
        assert!(refused.ends_with("it gave no reason"), "{refused}");
        let pass = json!({"verdict": "pass", "head": HEAD, "findings": []});
        assert!(unable_to_run("", Some(&pass)).is_none());
        assert!(first_read("", Some(&pass)).unwrap().pass);
    }

    /// Only IDs Archon recorded make a re-review: a first read that gives
    /// IDs of its own, or unknown ones, keeps its test gaps blocking.
    #[test]
    fn a_read_naming_no_recorded_id_keeps_its_test_gaps_blocking() {
        let gap = json!({"title": "No test for the timeout", "blocking": true, "category": "test-gap", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}});
        let own = json!({"title": "Typo", "blocking": false, "id": "agt_self:2"});
        let unknown = json!({
            "verdict": "fail", "head": HEAD,
            "resolved_findings": ["agt_ghost:1"], "findings": [gap, own]
        });
        for earlier in [BTreeSet::new(), earlier()] {
            let read = Verdict::read_result("", Some(&unknown), &earlier).unwrap();
            assert!(!read.pass, "{earlier:?}");
            assert_eq!(read.blocking, Some(1), "{earlier:?}");
        }
        let passed = json!({"verdict": "pass", "head": HEAD, "findings": [gap, own]});
        let error = Verdict::read_result("", Some(&passed), &earlier()).unwrap_err();
        assert!(error.contains("lists a blocking finding"), "{error}");
    }

    /// A pass stands beside follow-ups and falls to a blocking finding; a fail
    /// fails whatever it lists, so only its blocking findings name a round.
    #[test]
    fn a_fail_always_fails_and_only_blocking_findings_unseat_a_pass() {
        let follow_ups = json!([
            {"title": "Rename the helper", "blocking": false},
            {"title": "Tidy the comment", "blocking": false, "severity": "low"}
        ]);
        let data = json!({"verdict": "fail", "head": HEAD, "findings": follow_ups});
        let read = first_read("", Some(&data)).unwrap();
        assert!(!read.pass, "a fail with follow-ups alone still fails");
        assert_eq!((read.findings, read.blocking), (Some(2), Some(0)));
        assert!(read.blocking_findings.is_empty());
        let data = json!({"verdict": "pass", "head": HEAD, "findings": follow_ups});
        assert!(first_read("", Some(&data)).unwrap().pass);

        let mixed = json!([
            {"title": "Drops the tail", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}},
            {"title": "Rename the helper", "blocking": false},
            {"title": "Unmarked", "severity": "medium", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
        ]);
        let data = json!({"verdict": "fail", "head": HEAD, "findings": mixed});
        let read = first_read("", Some(&data)).unwrap();
        assert!(!read.pass);
        assert_eq!(read.blocking, Some(2));
        assert_eq!(
            read.blocking_findings,
            [
                "Drops the tail (citation: the request; probe: {\"command\":\"cargo test\",\"expected\":\"ok\",\"observed\":\"FAILED\"})",
                "Unmarked (citation: the request; probe: {\"command\":\"cargo test\",\"expected\":\"ok\",\"observed\":\"FAILED\"})"
            ]
        );

        let empty = json!({"verdict": "fail", "head": HEAD, "findings": []});
        assert!(!first_read("", Some(&empty)).unwrap().pass);
        let marked_high = json!([{"title": "x", "blocking": false, "severity": "high"}]);
        let data = json!({"verdict": "fail", "head": HEAD, "findings": marked_high});
        let read = first_read("", Some(&data)).unwrap();
        assert_eq!(
            (read.pass, read.blocking),
            (false, Some(0)),
            "the mark decides"
        );
        let data = json!({"verdict": "pass", "head": HEAD, "findings": marked_high});
        assert!(
            first_read("", Some(&data)).unwrap().pass,
            "nor disputes a pass"
        );
        let unmarked_high = json!([{"title": "x", "severity": "high", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
        let data = json!({"verdict": "fail", "head": HEAD, "findings": unmarked_high});
        assert!(!first_read("", Some(&data)).unwrap().pass);
        let pass_blocking = json!([{"title": "x", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
        let data = json!({"verdict": "pass", "head": HEAD, "findings": pass_blocking});
        let refused = first_read("", Some(&data)).unwrap_err();
        assert!(
            refused.contains("passes but lists a blocking finding"),
            "{refused}"
        );
    }

    #[test]
    fn what_each_reviewer_returned_is_recorded_and_shown() {
        let mut result = json!({"review": {"verdict": "pass"}});
        let read = Verdict {
            pass: false,
            head: HEAD.into(),
            base: None,
            scope_known: true,
            findings: Some(3),
            blocking: Some(3),
            blocking_findings: vec!["a".into(), "b".into(), "c".into()],
            listed_findings: Vec::new(),
            resolved_findings: Vec::new(),
            open_findings: Some(Vec::new()),
            escalate: None,
        };
        record_reads(&mut result, &[("agt_r".into(), read)]);
        record_corrections(&mut result, &["agt_x -> agt_r".to_owned()]);
        let lines = verdict_lines(Some(&result));
        assert_eq!(lines[0], "reviewer id corrected: agt_x -> agt_r");
        let shown = format!("reviewer agt_r: fail at {HEAD} from whole change, 3 finding(s)");
        assert_eq!(lines[1], shown);
        record_check(&mut result, None);
        assert!(
            verdict_lines(Some(&result)).is_empty(),
            "Archon's finding replaces it"
        );
    }

    #[test]
    fn finding_links_are_optional_in_every_verdict_form() {
        let metadata = json!({
            "head": HEAD,
            "findings": [
                {"title": "still open", "blocking": true, "id": "agt_prior:1", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}},
                {"title": "another blocker", "blocking": true, "id": "agt_prior:0", "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}
            ],
            "resolved_findings": ["agt_prior:2", "invalid", null]
        });
        let mut structured = metadata.clone();
        structured["verdict"] = json!("fail");
        let summary = structured.to_string();
        for (summary, result) in [
            ("", Some(&structured)),
            (summary.as_str(), None),
            ("VERDICT: FAIL", Some(&metadata)),
        ] {
            let read = first_read(summary, result).unwrap();
            assert!(!read.pass);
            assert_eq!(read.blocking, Some(2));
            assert_eq!(read.listed_findings[0].id.as_deref(), Some("agt_prior:1"));
            assert_eq!(read.listed_findings[1].id, None);
            assert_eq!(read.resolved_findings, ["agt_prior:2"]);
        }
    }

    #[test]
    fn a_verdict_is_read_in_any_letter_case() {
        for (word, expected) in [
            ("PASS", true),
            ("Pass", true),
            (" fail ", false),
            ("FAIL", false),
            ("Passed", true),
            ("**APPROVED**", true),
            ("Rejected", false),
        ] {
            let verdict = json!({"verdict": word, "head": "abcdef1"});
            let read = Verdict::read(Some(&verdict)).unwrap();
            assert_eq!(read.pass, expected, "{word:?}");
        }
        let refused = Verdict::read(Some(&json!({"verdict": "unsure", "head": "abcdef1"})));
        assert!(refused.unwrap_err().contains("not \"pass\" or \"fail\""));
    }

    #[test]
    fn a_review_record_verdict_is_read_in_any_letter_case() {
        let upper = read(pass(json!({"verdict": "PASS",
            "reviewer_models": ["a/1"], "reviewer_agents": ["agt_r"]})));
        assert!(upper.is_ok(), "{upper:?}");
        let skipped = read(json!({"review": {"verdict": "Skipped", "reason": "a typo"}}));
        assert!(skipped.is_ok(), "{skipped:?}");
        let claimed = json!({"review": {"verdict": "Pass", "reviewers": ["agt_r"]}});
        assert_eq!(claimed_reviewers(&claimed), Some(vec!["agt_r".to_string()]));
        let other = read(json!({"review": {"verdict": "Maybe"}})).unwrap_err();
        assert!(other.contains("\"Maybe\""), "{other}");
    }

    fn pass(extra: Value) -> Value {
        let mut review = json!({"verdict": "pass", "reviewers": ["agt_r"]});
        review
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({"review": review})
    }

    fn checked(model: &str, agent: &str) -> Reviewer {
        Reviewer {
            model: model.into(),
            agent: agent.into(),
        }
    }

    #[test]
    fn a_pass_names_its_reviewer_and_a_skip_its_reason() {
        let passed = read(pass(
            json!({"reviewer_models": ["a/1"], "reviewer_agents": ["agt_r"]}),
        ));
        assert_eq!(passed.unwrap().line(), "REVIEW: pass, by a/1 (agent agt_r)");
        let skipped = read(json!({"review": {"verdict": "skipped", "reason": "a typo\nfix"}}));
        assert_eq!(skipped.unwrap().line(), "REVIEW: skipped: a typo fix");
    }

    #[test]
    fn anything_short_of_a_pass_or_a_reasoned_skip_is_refused() {
        let none = read_with(None, ONE).unwrap_err();
        assert!(none.contains("no `review`"), "{none}");
        for (structured, why) in [
            (json!({"verdict": "pass"}), "no `review` object"),
            (json!({"review": {}}), "`review.verdict` is missing"),
            (json!({"review": {"verdict": "pass"}}), "not checked"),
            (json!({"review": {"verdict": "skipped"}}), "`review.reason`"),
            (
                json!({"review": {"verdict": "fail", "reviewers": ["agt_r"]}}),
                "verdict is `fail`",
            ),
            (json!({"review": {"verdict": "Maybe"}}), "\"Maybe\""),
            (
                json!({"review": {"verdict": "changes_requested"}}),
                "verdict is `fail` (\"changes_requested\")",
            ),
            (json!({"review": {"verdict": "Approved"}}), "not checked"),
            (json!({"review": "pass"}), "`review.verdict` is missing"),
        ] {
            let refused = read(structured.clone()).unwrap_err();
            assert!(refused.contains(why), "{structured}: {refused}");
        }
    }

    #[test]
    fn a_pass_counts_only_with_the_reviewers_archon_found() {
        let unchecked = read(pass(json!({}))).unwrap_err();
        assert!(
            unchecked.contains("not checked its reviewers"),
            "{unchecked}"
        );
        let refuted = pass(
            json!({"reviewer_models": ["a/1"], "reviewer_agents": ["agt_r"],
            "unverified": "no such agent"}),
        );
        let why = read(refuted).unwrap_err();
        assert!(
            why.starts_with("`review.reviewers`: no such agent. "),
            "{why}"
        );
        let stored_before = json!({"review": {"verdict": "pass", "reviewer_model": "a/1",
            "reviewer_agent": "agt_old"}});
        assert_eq!(
            read(stored_before).unwrap().line(),
            "REVIEW: pass, by a/1 (agent agt_old)"
        );
    }

    #[test]
    fn the_run_s_review_level_sets_how_many_reviewers_must_pass() {
        let three = json!({"review": {"verdict": "pass",
            "reviewer_models": ["a/1", "b/2", "a/1"],
            "reviewer_agents": ["agt_1", "agt_2", "agt_3"]}});
        let held = Evidence::read(Some(&three), THREE).unwrap();
        assert_eq!(
            held.line(),
            "REVIEW: pass, by a/1 (agent agt_1), b/2 (agent agt_2), a/1 (agent agt_3)"
        );
        assert!(
            Evidence::read(Some(&three), ONE).is_ok(),
            "more than needed passes"
        );
        let one = pass(json!({"reviewer_models": ["a/1"], "reviewer_agents": ["agt_r"]}));
        let short = read_with(Some(&one), THREE).unwrap_err();
        assert!(short.contains("needs 3 independent reviewers"), "{short}");
        assert!(short.contains("names 1. Expected: "), "{short}");
        let half_checked = json!({"review": {"verdict": "pass",
            "reviewer_models": ["a/1", "b/2"], "reviewer_agents": ["agt_1"]}});
        let unchecked = read_with(Some(&half_checked), ONE).unwrap_err();
        assert!(unchecked.contains("not checked"), "{unchecked}");
    }

    #[test]
    fn a_skip_stands_only_where_a_ship_agent_still_judges_it() {
        let skipped = json!({"review": {"verdict": "skipped", "reason": "a typo"}});
        assert!(Evidence::read(Some(&skipped), ONE_OR_SKIP).is_ok());
        for duty in [ONE, THREE] {
            let refused = read_with(Some(&skipped), duty).unwrap_err();
            assert!(refused.contains("\"skipped\""), "{refused}");
            assert!(refused.contains(&duty.reviewers.to_string()), "{refused}");
        }
        assert_eq!(
            on_record(Some(&skipped)).unwrap(),
            "REVIEW: skipped: a typo"
        );
    }

    #[test]
    fn incomplete_delivery_carries_reason_count_and_list_and_cannot_be_forged() {
        let forged = json!({"review": {"verdict": "incomplete"}});
        assert!(read_with(Some(&forged), ONE).is_err());

        let mut verified = json!({"commit": HEAD, "review": {"verdict": "pass"}});
        record_incomplete(
            &mut verified,
            "round cap (3 rounds)",
            &[
                "src/a.rs:12 missing bounds check".into(),
                "src/b.rs:5 panics on empty".into(),
            ],
        );
        let held = Evidence::read(Some(&verified), ONE).expect("Archon-recorded incomplete passes");
        assert_eq!(
            held.line(),
            "REVIEW: incomplete: round cap (3 rounds); open blocking findings: 2\n\
             - src/a.rs:12 missing bounds check\n\
             - src/b.rs:5 panics on empty"
        );
        assert_eq!(on_record(Some(&verified)), Some(held.line()));

        let mut empty = json!({"commit": HEAD});
        record_incomplete(&mut empty, "unreadable verdict after restate", &[]);
        let held = Evidence::read(Some(&empty), ONE).unwrap();
        assert_eq!(
            held.line(),
            "REVIEW: incomplete: unreadable verdict after restate; open blocking findings: 0"
        );
    }

    #[test]
    fn escalation_request_parses_from_reviewer_verdict() {
        let data = json!({
            "verdict": "fail",
            "head": HEAD,
            "findings": [{"title": "lock inversion", "blocking": true, "evidence": ["src/lock.rs:10"]}],
            "escalate": {
                "model": "codex/gpt-6.2-astra",
                "focus": "lock ordering in src/lock.rs",
                "reason": "touches shared concurrency state"
            }
        });
        let read = Verdict::read(Some(&data)).unwrap();
        assert_eq!(
            read.escalate,
            Some(EscalationRequest {
                model: "codex/gpt-6.2-astra".into(),
                focus: "lock ordering in src/lock.rs".into(),
                reason: "touches shared concurrency state".into(),
            })
        );
    }

    /// The lead names agents; the models and agents on record are Archon's.
    #[test]
    fn archons_finding_replaces_what_the_agent_wrote_about_it() {
        let mut forged = pass(json!({"reviewer_agents": ["agt_forged"],
            "reviewer_models": ["a/forged"], "reviewer_agent": "x", "reviewer_model": "y"}));
        assert_eq!(claimed_reviewers(&forged).unwrap(), ["agt_r"]);
        record_check(&mut forged, Some(Err(Refusal::work("agt_r failed it"))));
        let why = read(forged.clone()).unwrap_err();
        assert!(
            why.starts_with("`review.reviewers`: agt_r failed it. "),
            "{why}"
        );
        record_check(&mut forged, Some(Ok(vec![checked("a/1", "agt_r")])));
        for legacy in ["reviewer_agent", "reviewer_model"] {
            assert_eq!(forged["review"].get(legacy), None, "{legacy}");
        }
        assert_eq!(
            read(forged).unwrap().line(),
            "REVIEW: pass, by a/1 (agent agt_r)"
        );

        let mut skipped = json!({"review": {"verdict": "skipped", "reason": "a typo",
            "reviewer_agents": ["agt_forged"]}});
        assert_eq!(claimed_reviewers(&skipped), None);
        record_check(&mut skipped, None);
        assert_eq!(skipped["review"].get("reviewer_agents"), None);
        let several = json!({"review": {"verdict": "pass", "reviewers": ["agt_1", " ", "agt_2"]}});
        assert_eq!(claimed_reviewers(&several).unwrap(), ["agt_1", "agt_2"]);
        let unnamed = json!({"review": {"verdict": "pass"}});
        assert_eq!(claimed_reviewers(&unnamed).unwrap(), Vec::<String>::new());
    }

    /// Only Archon says which unnamed reviewers a pass rests on.
    #[test]
    fn archon_records_the_earlier_reviewers_it_added_and_nothing_forged() {
        let mut forged = pass(json!({"implicit_reviewer_agents": ["agt_forged"]}));
        record_check(&mut forged, Some(Ok(vec![checked("a/1", "agt_r")])));
        record_implicit(&mut forged, &[]);
        assert_eq!(forged["review"].get("implicit_reviewer_agents"), None);
        record_implicit(&mut forged, &["agt_whole".to_owned()]);
        assert_eq!(
            forged["review"]["implicit_reviewer_agents"],
            json!(["agt_whole"])
        );
        assert_eq!(
            read(forged).unwrap().line(),
            "REVIEW: pass, by a/1 (agent agt_r)"
        );
    }

    /// Only Archon says which commit a pass was held to, and only a counted pass has one.
    #[test]
    fn the_reviewed_head_is_archons_and_only_a_counted_pass_has_one() {
        let head = "c".repeat(40);
        let mut forged =
            pass(json!({"reviewed_head": "d".repeat(40), "reviewed_fork": "d".repeat(40)}));
        assert_eq!(reviewed_head(Some(&forged)), None, "unchecked");
        record_check(&mut forged, Some(Ok(vec![checked("a/1", "agt_r")])));
        assert_eq!(
            reviewed_head(Some(&forged)),
            None,
            "the forged head is dropped"
        );
        record_reviewed_head(&mut forged, &head);
        assert_eq!(reviewed_head(Some(&forged)), Some(head.clone()));
        assert_eq!(reviewed_fork(Some(&forged)), None, "no fork recorded");
        let fork = "e".repeat(40);
        record_reviewed_fork(&mut forged, &fork);
        assert_eq!(reviewed_fork(Some(&forged)), Some(fork));
        record_check(&mut forged, Some(Err(Refusal::work("agt_r failed it"))));
        assert_eq!(reviewed_head(Some(&forged)), None, "a refused pass");
        assert_eq!(reviewed_fork(Some(&forged)), None, "a refused pass");
    }

    #[test]
    fn a_reviewer_s_verdict_names_the_commit_it_read() {
        let full = json!({"verdict": "pass", "head": "ABCDEF1", "findings": []});
        let read = Verdict::read(Some(&full)).unwrap();
        assert!(read.pass && read.base.is_none());
        assert_eq!(read.head, "abcdef1");
        let delta = json!({"verdict": "fail", "head": "abcdef1", "base": "1234567"});
        let read = Verdict::read(Some(&delta)).unwrap();
        assert!(!read.pass);
        assert_eq!(read.base.as_deref(), Some("1234567"));
        let marked = json!({"verdict": "pass", "head": "5d240fa...", "base": "e803fef…"});
        let read = Verdict::read(Some(&marked)).unwrap();
        assert_eq!(
            (read.head.as_str(), read.base.as_deref()),
            ("5d240fa", Some("e803fef"))
        );
        for (structured, why) in [
            (None, "no structured verdict"),
            (Some(json!({"head": "abcdef1"})), "no `verdict`"),
            (
                Some(json!({"verdict": "maybe", "head": "abcdef1"})),
                "\"maybe\"",
            ),
            (Some(json!({"verdict": "pass"})), "`head`"),
            (Some(json!({"verdict": "pass", "head": "abc"})), "`head`"),
            (Some(json!({"verdict": "pass", "head": "HEAD~1"})), "`head`"),
            (Some(json!({"verdict": "pass", "head": "abc..."})), "`head`"),
            (
                Some(json!({"verdict": "pass", "head": "abcdef1......"})),
                "`head`",
            ),
            (Some(json!({"verdict": "pass", "head": "..."})), "`head`"),
            (
                Some(json!({"verdict": "pass", "head": "abcdef1", "base": "main"})),
                "`base`",
            ),
        ] {
            let refused = Verdict::read(structured.as_ref()).unwrap_err();
            assert!(refused.contains(why), "{structured:?}: {refused}");
        }
    }

    #[test]
    fn auto_completed_reviews_carry_json_in_the_summary() {
        let capture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/review-results.json")).unwrap();
        let reviews = capture["reviewers"].as_array().unwrap();
        assert_eq!(reviews.len(), 4);
        for (review, pass) in reviews.iter().zip([true, false, true, true]) {
            let result = &review["result"];
            assert!(result.get("structured").is_none());
            let summary = result["summary"].as_str().unwrap();
            let data: Value = serde_json::from_str(summary).unwrap();
            if !pass {
                // Unproven blockers become follow-ups.
                let read = first_read(summary, None).unwrap();
                assert_eq!((read.pass, read.blocking), (false, Some(0)));
                assert!(read.listed_findings.iter().all(|f| !f.blocking));
                continue;
            }
            let verdict = first_read(summary, result.get("structured")).unwrap();
            assert_eq!(verdict.pass, pass, "{}", review["agent"]);
            assert_eq!(verdict.head, data["head"]);
            assert_eq!(verdict.base.as_deref(), data["base"].as_str());
        }
    }

    #[test]
    fn reviews_that_write_out_their_complete_task_call_are_read() {
        let capture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/wrapped-review-results.json"
        ))
        .unwrap();
        let reviews = capture["reviewers"].as_array().unwrap();
        assert_eq!(reviews.len(), 2);
        for review in reviews {
            let summary = review["result"]["summary"].as_str().unwrap();
            let data: Value = serde_json::from_str(summary).unwrap();
            assert!(data.get("verdict").is_none(), "{}", review["agent"]);
            let verdict = first_read(summary, None).unwrap();
            assert!(verdict.pass, "{}", review["agent"]);
            assert_eq!(verdict.head, data["structured"]["head"]);
            assert_eq!(verdict.base.as_deref(), data["structured"]["base"].as_str());
        }
    }

    #[test]
    fn only_a_whole_complete_task_call_is_unwrapped() {
        let pass = json!({"verdict": "pass", "head": "abcdef1"});
        let fail = json!({"verdict": "fail", "head": "1234567"});
        let own = json!({"verdict": "fail", "head": "1234567", "summary": "s", "structured": pass});
        let verdict = first_read(&own.to_string(), None).unwrap();
        assert!(!verdict.pass, "a top-level verdict is the reviewer's own");
        for refused in [
            json!({"summary": "s", "structured": "pass"}),
            json!({"summary": "s", "structured": {"verdict": "pass"}}),
            json!({"structured": pass}),
            json!({"summary": 1, "structured": pass}),
            json!({"summary": "s", "structured": {"summary": "s", "structured": fail}}),
        ] {
            assert!(first_read(&refused.to_string(), None).is_err(), "{refused}");
        }
        let wrapped = json!({"summary": "s", "structured": fail}).to_string();
        assert!(!first_read(&wrapped, None).unwrap().pass);
    }

    #[test]
    fn summary_json_never_overrides_a_structured_verdict_or_error() {
        let pass = json!({"verdict": "pass", "head": "abcdef1"}).to_string();
        let fail = json!({"verdict": "fail", "head": "abcdef1"});
        let verdict = first_read(&pass, Some(&fail)).unwrap();
        assert!(!verdict.pass);
        assert_eq!(verdict.head, "abcdef1");
        let elsewhere = json!({"verdict": "fail", "head": "1234567"});
        let refused = first_read(&pass, Some(&elsewhere)).unwrap_err();
        assert!(refused.contains("names two commits"), "{refused}");
        let headless = json!({"verdict": "pass"});
        assert!(first_read(&pass, Some(&headless)).is_err());
        for verdictless in [
            Value::Null,
            json!("pass"),
            json!({}),
            json!({"findings": []}),
        ] {
            let read = first_read(&pass, Some(&verdictless)).unwrap();
            assert!(read.pass, "{verdictless}: falls back to the summary");
        }
    }

    #[test]
    fn a_summary_must_be_a_complete_json_verdict_on_a_commit() {
        let pass = json!({"verdict": "pass", "head": "abcdef1"}).to_string();
        for summary in [
            "".to_owned(),
            "Reviewed; no findings. VERDICT: PASS".to_owned(),
            format!("Reviewed: {pass}"),
            format!("{pass} VERDICT: PASS"),
            format!("{pass}{pass}"),
            format!("{pass}\n{pass}"),
            "{\"verdict\":\"pass\"".to_owned(),
            "null".to_owned(),
            format!("[{pass}]"),
            "{}".to_owned(),
            json!({"verdict": "unsure", "head": "abcdef1"}).to_string(),
            json!({"verdict": "pass"}).to_string(),
            json!({"verdict": "pass", "head": "HEAD"}).to_string(),
            json!({"verdict": "pass", "head": "abcdef1", "base": "main"}).to_string(),
        ] {
            assert!(first_read(&summary, None).is_err(), "{summary}");
        }
        assert!(first_read(&format!(" \n{pass}\n"), None).unwrap().pass);
        // The JSON names the commit and states the pass; the line after it agrees.
        let read = first_read(&format!("{pass}\nVERDICT: PASS"), None).unwrap();
        assert!(read.pass && read.head == "abcdef1");
    }

    #[test]
    fn gate_review_results_keep_their_expected_outcomes() {
        let capture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/gate-refusals.json")).unwrap();
        let reviews = capture["reviewers"].as_array().unwrap();
        assert_eq!(reviews.len(), 12);
        for review in reviews {
            let (agent, result) = (&review["agent"], &review["result"]);
            let summary = result["summary"].as_str().unwrap();
            let read = first_read(summary, result.get("structured"));
            match review["now"].as_str().unwrap() {
                "pass" => {
                    let read = read.unwrap_or_else(|e| panic!("{agent}: {e}"));
                    let data = summary_json(summary).unwrap();
                    assert!(read.pass, "{agent}");
                    assert_eq!(read.head, data["head"], "{agent}");
                    assert_eq!(read.base.as_deref(), data["base"].as_str(), "{agent}");
                    assert!(serde_json::from_str::<Value>(summary).is_err(), "{agent}");
                }
                // Unproven blockers become follow-ups.
                "fail" => match read {
                    Ok(read) => assert!(!read.pass, "{agent}"),
                    Err(why) => assert!(why.starts_with(UNCITED_BLOCKER_REFUSAL), "{agent}: {why}"),
                },
                "refused" => assert!(read.is_err(), "{agent}: {read:?}"),
                other => panic!("{agent}: unknown outcome {other}"),
            }
        }
    }

    #[test]
    fn regate_accepts_the_follow_up_verdict_and_refuses_unreadable_shapes() {
        let capture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/regate-refusals.json")).unwrap();
        let reviews = capture["reviewers"].as_array().unwrap();
        assert_eq!(reviews.len(), 3);
        for review in reviews {
            let (agent, result) = (&review["agent"], &review["result"]);
            let summary = result["summary"].as_str().unwrap();
            let read = first_read(summary, result.get("structured"));
            match review["now"].as_str().unwrap() {
                "pass" => {
                    let read = read.unwrap_or_else(|e| panic!("{agent}: {e}"));
                    assert!(read.pass && read.head == result["structured"]["head"]);
                    assert_eq!((read.findings, read.blocking), (Some(1), Some(0)));
                }
                "refused" => assert!(read.is_err(), "{agent}: {read:?}"),
                other => panic!("{agent}: unknown outcome {other}"),
            }
        }
    }

    /// `approve_with_nonblocking_finding` is a pass only as a whole verdict
    /// field with a head and no blocking finding, never from prose.
    #[test]
    fn a_pass_with_follow_ups_word_passes_only_as_a_pass_would() {
        let follow_up = json!({"title": "t", "blocking": false});
        let given = |verdict: &str, findings: Value| json!({"verdict": verdict, "head": HEAD, "findings": findings});
        for word in [
            "approve_with_nonblocking_finding",
            "Pass_With_Nonblocking_Findings",
        ] {
            let read = Verdict::read(Some(&given(word, json!([follow_up])))).unwrap();
            assert!(read.pass && read.blocking == Some(0), "{word}");
            let summary = given(word, json!([])).to_string();
            assert!(first_read(&summary, None).unwrap().pass, "{word}");
        }
        let word = "approve_with_nonblocking_finding";
        let blocking = json!([{"title": "t", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
        let headless = json!({"verdict": word, "findings": []});
        let taken_back = format!("{}\n\nDo not merge yet.", given(word, json!([])));
        for (summary, structured) in [
            ("reviewed".to_owned(), Some(given(word, blocking.clone()))),
            (
                "reviewed".to_owned(),
                Some(json!({"verdict": word, "head": "main"})),
            ),
            ("reviewed".to_owned(), Some(headless.clone())),
            (headless.to_string(), None),
            (taken_back, None),
            (format!("head: {HEAD}\nVERDICT: {word}"), None),
            (format!("{word}: head {HEAD}"), None),
            (
                "reviewed".to_owned(),
                Some(given("approve_with_blocking_finding", json!([]))),
            ),
            (
                "reviewed".to_owned(),
                Some(given("approve_with_nonblocking_finding_pending", json!([]))),
            ),
        ] {
            let read = first_read(&summary, structured.as_ref());
            assert!(read.is_err(), "{summary} {structured:?}: {read:?}");
        }
    }

    #[test]
    fn a_json_verdict_opening_a_summary_counts_only_as_it_states() {
        let pass = json!({"verdict": "pass", "head": HEAD, "base": "1234567"}).to_string();
        let fail = json!({"verdict": "fail", "head": HEAD}).to_string();
        let explained = format!("{pass}\n\nChecks: 12 tests passed; `git diff --check` clean.");
        let read = first_read(&explained, None).unwrap();
        assert!(read.pass && read.base.as_deref() == Some("1234567"));
        let read = first_read(&format!("{fail}\n\nVERDICT: FAIL"), None).unwrap();
        assert!(!read.pass);
        let blocking = json!({"verdict": "pass", "head": HEAD,
            "findings": [{"title": "t", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]});
        let newer = "fedcba9876543210fedcba9876543210fedcba98";
        for summary in [
            format!("{pass}\n\nChanges needed before merge."),
            format!("{pass}\n\nTwo issues found in the retry path."),
            format!("{pass}\n\nThe ledger is still broken under contention.\nVERDICT: PASS"),
            format!("{pass}\nVERDICT: PASS — merge only with green CI"),
            format!("{pass}\nVERDICT: FAIL"),
            format!("{fail}\nVERDICT: PASS"),
            format!("{pass}\nVERDICT: FAIL\nVERDICT: PASS"),
            format!("{pass}\nhead: {newer}\nVERDICT: PASS"),
            format!("{blocking}\nVERDICT: PASS"),
            format!("{}\nVERDICT: PASS", json!({"verdict": "pass"})),
            format!("Reviewed:\n{pass}\nVERDICT: PASS"),
            format!("  {pass}\nVERDICT: PASS"),
            format!("{pass}\n```json\n{fail}\n```\nVERDICT: PASS"),
            format!("{pass}\nAll checks pass. VERDICT: PASS"),
        ] {
            let refused = first_read(&summary, None);
            assert!(refused.is_err(), "{summary}: {refused:?}");
        }
        let structured = json!({"verdict": "pass", "head": HEAD});
        let taken_back = format!("{pass}\n\nDo not merge yet.");
        assert!(first_read(&taken_back, Some(&structured)).is_err());
        let report = json!({"tests": 12}).to_string();
        let explained = format!("{report}\nOnly docs changed.\nhead: {HEAD}\nVERDICT: PASS");
        assert!(first_read(&explained, None).unwrap().pass);
    }

    /// A summary opening with JSON keeps every check a fenced block or a
    /// second object below it was evidence for.
    #[test]
    fn json_below_a_leading_object_still_disputes_a_pass() {
        let pass = json!({"verdict": "pass", "head": HEAD}).to_string();
        let report = json!({"tests": 12}).to_string();
        let structured = json!({"verdict": "pass", "head": HEAD});
        let fenced = |data: Value| format!("```json\n{data}\n```");
        let fail = fenced(json!({"verdict": "fail"}));
        let blocking = fenced(
            json!({"findings": [{"title": "t", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]}),
        );
        let elsewhere = fenced(json!({"head": "fedcba9876543"}));
        let line_form = format!("{pass}\n{fail}\nhead: {HEAD}\nVERDICT: PASS");
        assert!(first_read(&line_form, None).is_err(), "{line_form}");
        for summary in [
            format!("{report}\n{fail}"),
            format!("{report}\n{blocking}"),
            format!("{report}\n{elsewhere}"),
            format!("{{draft\n{fail}"),
        ] {
            let read = first_read(&summary, Some(&structured));
            assert!(read.is_err(), "{summary}: {read:?}");
        }
        let second = format!("{pass}\nAlso:\n{{\"head\": \"fedcba9876543\"}}");
        assert!(first_read(&second, None).is_err(), "{second}");
    }

    #[test]
    fn every_top_level_review_claim_must_agree_before_approval() {
        let pass = json!({"verdict":"pass","head":HEAD});
        let hold = json!({"verdict":"incomplete","head":HEAD});
        let stale = json!({"verdict":"pass","head":"abcdef0"});
        let blocker = json!({"findings":[{"blocking":true,"summary":"lost input"}]});
        let approval = format!("**Round 3 verdict: Approve, 0 blockers**\nHead: {HEAD}");
        assert!(first_read(&approval, None).unwrap().pass);
        for conflict in [
            format!("Review result:\n{hold}\n{approval}"),
            format!("~~~json\n{stale}\n~~~\n~~~json\n{pass}\n~~~\n{approval}"),
            format!("{blocker}\n~~~json\n{pass}\n~~~"),
            format!("Verdict: PASS\nDo not merge.\n{approval}"),
            format!("Final round result: {hold}\n~~~json\n{pass}\n~~~"),
            format!("{approval}\nbase: not-a-commit"),
        ] {
            for data in [None, Some(&pass)] {
                assert!(first_read(&conflict, data).is_err(), "{conflict}");
            }
        }
    }

    #[test]
    fn compare_wrapped_claims_and_agree_on_the_longest_commit() {
        let short = "aaaaaaa";
        let first = format!("{short}{}", "0".repeat(33));
        let second = format!("{short}{}", "1".repeat(33));
        let pass = json!({"verdict":"pass","head":short});
        let fenced = |val: Value| format!("~~~json\n{val}\n~~~");
        let report = fenced(pass.clone());
        for wrapper in [
            json!({"summary":"Verdict: PASS","structured":{"verdict":"pass","head":"bbbbbbb"}}),
            json!({"summary":"Verdict: FAIL","structured":pass}),
            json!({"summary":"Verdict: PASS\nHead: bbbbbbb","structured":pass}),
        ] {
            let text = format!("{}\n{report}", fenced(wrapper));
            assert!(first_read(&text, Some(&pass)).is_err(), "{text}");
        }
        let blocked = json!({"findings": [{
            "blocking": true, "summary": "data loss", "citation": "preserve all rows",
            "probe": {"command": "count rows", "expected": "2", "observed": "1"}
        }]});
        assert!(first_read(&format!("    {blocked}"), Some(&pass)).is_err());
        let fail = json!({"verdict":"incomplete","head":short});
        assert!(first_read(&format!("- {fail}\n{report}"), Some(&pass)).is_err());
        assert!(first_read(&format!("Head: {first}\nHead: {second}"), Some(&pass)).is_err());
        let agrees = format!("Verdict: PASS\n\n> Verdict: FAIL\n\nVerdict: PASS\nHead: {first}");
        let accepted = first_read(&agrees, Some(&pass)).unwrap();
        assert!(accepted.pass);
        assert_eq!(accepted.head, first);
    }

    /// A result `word` gives as its verdict, with `findings`, on each path a
    /// verdict arrives through: `structured`, summary JSON, a `VERDICT:` line.
    fn on_every_path(word: &str, findings: &Value) -> [(&'static str, Result<Verdict, String>); 3] {
        let data = json!({"verdict": word, "head": HEAD, "findings": findings});
        let line = format!("Reviewed.\nhead: {HEAD}\nVERDICT: {word}");
        let listed = json!({"findings": findings});
        [
            ("structured", first_read("Reviewed.", Some(&data))),
            ("summary JSON", first_read(&data.to_string(), None)),
            ("VERDICT line", first_read(&line, Some(&listed))),
        ]
    }

    /// Spellings of `word` a reviewer may write: letter case and `_`, `-`, space.
    fn spellings(word: &str) -> Vec<String> {
        let mut all = vec![word.to_owned(), word.to_uppercase()];
        all.extend(['_', '-'].map(|join| word.replace(' ', &join.to_string())));
        all
    }

    #[test]
    fn a_fail_word_fails_on_every_path_whatever_the_findings() {
        let lists = [
            json!([]),
            json!([{"title": "rename", "blocking": false}]),
            json!([{"title": "data loss", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]),
        ];
        assert!(archon_core::run::FAIL_WORDS.contains(&"changes requested"));
        for word in archon_core::run::FAIL_WORDS
            .iter()
            .flat_map(|w| spellings(w))
        {
            for findings in &lists {
                for (path, read) in on_every_path(&word, findings) {
                    let read = read.unwrap_or_else(|e| panic!("{word} by {path}: {e}"));
                    assert!(!read.pass, "{word} by {path} with {findings}");
                }
            }
        }
    }

    #[test]
    fn a_pass_word_passes_beside_follow_ups_and_falls_to_a_blocking_finding() {
        let follow_up = json!([{"title": "rename", "blocking": false}]);
        let blocking = json!([{"title": "data loss", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
        for word in archon_core::run::PASS_WORDS
            .iter()
            .flat_map(|w| spellings(w))
        {
            for findings in [json!([]), follow_up.clone()] {
                for (path, read) in on_every_path(&word, &findings) {
                    let read = read.unwrap_or_else(|e| panic!("{word} by {path}: {e}"));
                    assert!(read.pass, "{word} by {path} with {findings}");
                }
            }
            for (path, read) in on_every_path(&word, &blocking) {
                let refused = read.expect_err(&format!("{word} by {path}"));
                assert!(refused.contains("blocking finding"), "{path}: {refused}");
            }
        }
    }

    #[test]
    fn any_other_word_stays_unreadable_and_is_never_called_a_pass() {
        let blocking = json!([{"title": "data loss", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]);
        for word in [
            "maybe",
            "changes",
            "requested",
            "needs",
            "approve_with_changes",
            "pass_fail",
        ] {
            for findings in [json!([]), blocking.clone()] {
                for (path, read) in on_every_path(word, &findings) {
                    let refused = read.expect_err(&format!("{word} by {path}"));
                    assert!(!refused.contains("passes"), "{word} by {path}: {refused}");
                    assert!(refused.contains(word), "it quotes {word}: {refused}");
                }
            }
        }
        let data = json!({"verdict": "maybe", "head": HEAD, "findings": blocking});
        let refused = Verdict::read(Some(&data)).unwrap_err();
        assert_eq!(
            refused,
            "its `verdict` is \"maybe\", not \"pass\" or \"fail\""
        );
    }

    #[test]
    fn a_review_record_reads_the_same_vocabulary_as_a_reviewer() {
        let checked = json!({"reviewer_models": ["a/1"], "reviewer_agents": ["agt_r"]});
        for word in ["LGTM", "approved", "Accepted"] {
            let mut record = pass(checked.clone());
            record["review"]["verdict"] = json!(word);
            assert!(read(record.clone()).is_ok(), "{word}");
            assert_eq!(claimed_reviewers(&record), Some(vec!["agt_r".to_owned()]));
        }
        for word in ["needs work", "REQUEST_CHANGES", "blocking"] {
            let record = json!({"review": {"verdict": word, "reviewers": ["agt_r"]}});
            assert!(
                read(record.clone())
                    .unwrap_err()
                    .contains("verdict is `fail`")
            );
            assert_eq!(claimed_reviewers(&record), None, "{word}");
        }
    }

    #[test]
    fn a_fail_with_follow_ups_fails_however_its_result_is_written() {
        let follow_up = json!([{"title": "rename", "blocking": false}]);
        let blocking = json!({"findings": [{"title": "data loss", "blocking": true, "citation": "the request", "probe": {"command": "cargo test", "expected": "ok", "observed": "FAILED"}}]});
        let fail = json!({"verdict": "fail", "head": HEAD, "findings": follow_up});
        for summary in [
            format!("{fail}\nhead: {HEAD}\nVERDICT: FAIL"),
            fail.to_string(),
            format!("```json\n{fail}\n```"),
        ] {
            for structured in [Some(&blocking), None] {
                let read = first_read(&summary, structured).expect(&summary);
                assert!(!read.pass, "{summary} {structured:?}");
                assert_eq!(read.blocking, Some(0), "its own list is read");
            }
        }
        let structured = json!({"verdict": "fail", "head": HEAD, "findings": follow_up});
        let summary = format!(
            "```json\n{}\n```",
            json!({"verdict": "fail", "findings": blocking["findings"]})
        );
        for summary in [summary.as_str(), "Done."] {
            let read = first_read(summary, Some(&structured)).unwrap();
            assert!(!read.pass, "{summary}");
        }
    }

    #[test]
    fn structured_verdict_keeps_the_base_stated_in_its_summary() {
        let verdict = json!({"verdict": "pass", "head": HEAD, "findings": []});
        let summary = "Base: 1234567abcd\nVERDICT: PASS";
        let read = first_read(summary, Some(&verdict)).unwrap();
        assert!(read.pass);
        assert_eq!(read.base.as_deref(), Some("1234567abcd"));

        let conflicting = format!("Base: 7654321\n{summary}");
        assert!(first_read(&conflicting, Some(&verdict)).is_err());
    }

    #[test]
    fn commit_lines_beside_a_json_verdict_name_what_it_read() {
        const OLD: &str = "0123456789abc";
        let headed = json!({"verdict": "pass", "head": HEAD, "findings": []});
        let unbased = format!("{headed}\n\nhead: {HEAD}\nbase: {OLD}\n\nVERDICT: PASS");
        // A delta read stays a delta read: no base would count it as the whole change.
        for summary in [
            unbased.clone(),
            format!("{headed}\nbase: {OLD}\nVERDICT: PASS"),
            format!("```json\n{headed}\n```\nbase: {OLD}"),
            format!(
                "{}\nbase: {OLD}\nVERDICT: PASS",
                json!({"verdict": "pass", "head": HEAD, "base": null})
            ),
        ] {
            let read = first_read(&summary, None).expect(&summary);
            assert_eq!(read.base.as_deref(), Some(OLD), "{summary}");
        }
        let lined = format!(
            "{}\nhead: {HEAD}\nVERDICT: PASS",
            json!({"verdict": "pass"})
        );
        let read = first_read(&lined, None).expect(&lined);
        assert_eq!((read.head.as_str(), read.base), (HEAD, None));
        let based = json!({"verdict": "pass", "head": HEAD, "base": OLD});
        for summary in [
            format!("{headed}\nhead: fedcba9876543\nVERDICT: PASS"),
            format!("{based}\nbase: fedcba9876543\nVERDICT: PASS"),
            format!("{headed}\nbase: {OLD}\nbase: fedcba9876543\nVERDICT: PASS"),
            format!("{headed}\nbase: the whole change\nVERDICT: PASS"),
            format!("{}\nbase: {OLD}\nVERDICT: PASS", json!({"verdict": "pass"})),
        ] {
            let read = first_read(&summary, None);
            assert!(read.is_err(), "{summary}: {read:?}");
        }
        let structured = json!({"base": "fedcba9876543"});
        let read = first_read(&unbased, Some(&structured));
        assert!(read.is_err(), "{read:?}");
    }

    #[test]
    fn a_long_reason_is_cut_to_one_summary_line() {
        let reason = "word ".repeat(200);
        let skipped = read(json!({"review": {"verdict": "skipped", "reason": reason}})).unwrap();
        let line = skipped.line();
        assert!(!line.contains('\n'), "{line}");
        let cap = archon_core::run::MAX_REVIEW_FIELD_CHARS;
        assert!(line.chars().count() <= cap + "REVIEW: skipped: ".len());
    }
}
