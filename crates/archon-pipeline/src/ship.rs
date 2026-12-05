//! What archond ships for a pipeline that declares `[pipeline.ship]`
//! (ARCHITECTURE §8.7): the record a stage puts on its result, the delivery
//! the driver asks of the daemon once every stage passed, and how it ended.
//! Pure data and parsing; git and `gh` live in the daemon.

use archon_core::repo::Attribution;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::record::{RecordError, Remedy};
use crate::review::Evidence;

pub use archon_core::run::SHIP_STEP;
/// GitHub refuses a longer pull request title.
pub const MAX_TITLE_CHARS: usize = 256;
/// GitHub refuses a body of 65536 characters; archond's own lines fit above this.
pub const MAX_BODY_CHARS: usize = 60_000;
/// The longest high-level summary kept, in characters.
pub const MAX_SUMMARY_CHARS: usize = 1_500;

/// What a stage reports of the commits it leaves to be shipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipRecord {
    /// `git rev-parse HEAD` when the stage finished.
    pub commit: String,
    /// `git rev-parse HEAD^{tree}`: the tree that was verified and reviewed.
    pub tree: String,
    pub title: String,
    /// The technical detail: approach, key files, checks, assumptions.
    pub body: String,
    /// What changed at a high level, before and now, from `pr.summary`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The verification commands the stage ran, as it listed them.
    pub checks: Vec<String>,
}

impl ShipRecord {
    /// Read the record from a stage's `structured` result. `Err` says what is
    /// missing or wrong, in words for the agent that wrote it.
    pub fn read(structured: Option<&Value>) -> Result<Self, RecordError> {
        let Some(data) = structured.filter(|data| data.is_object()) else {
            return Err(RecordError::new(
                "structured",
                "the result carries no `structured` object",
                "the object of your contract's Ship record section: `commit`, `tree` and \
                 `pr` with `title` and `body`",
            ));
        };
        if says_unfinished(Some(data)) {
            return Err(unfinished_refusal());
        }
        let commit = object_id(data, "commit")?;
        let tree = object_id(data, "tree")?;
        let (title, body) = pr_text_of(data)?;
        let checks = data.get("checks").and_then(Value::as_array);
        let checks = checks.into_iter().flatten().filter_map(Value::as_str);
        Ok(Self {
            commit,
            tree,
            title,
            body,
            summary: pr_summary(Some(data)),
            checks: checks.map(str::to_owned).collect(),
        })
    }
}

/// Whether a stage's `structured` result says its work is not done, by
/// `"unfinished": true`: such a result never passes a gate nor ships.
pub fn says_unfinished(structured: Option<&Value>) -> bool {
    structured.and_then(|data| data.get("unfinished")) == Some(&Value::Bool(true))
}

/// The refusal of a record that says its work is unfinished: only more work answers it.
fn unfinished_refusal() -> RecordError {
    RecordError::new(
        "unfinished",
        "`unfinished` is true: the result says its work is not done, and unfinished work \
         never ships",
        "finish the work, then hand in the record without `unfinished`",
    )
    .remedied_by(Remedy::Work)
}

/// The high-level summary of a result's `pr.summary`, cut to
/// [`MAX_SUMMARY_CHARS`]; `None` when it gives none.
pub fn pr_summary(structured: Option<&Value>) -> Option<String> {
    let summary = structured?.get("pr")?.get("summary")?.as_str()?.trim();
    if summary.is_empty() {
        return None;
    }
    let clipped = crate::gate::clip(summary, MAX_SUMMARY_CHARS);
    debug_assert!(!clipped.trim().is_empty());
    Some(clipped)
}

/// The reason a record stage gives for leaving nothing to ship, from
/// `structured.no_change.reason`; `None` when it claims no such thing.
/// A ship record beside it wins: a claim never stands in for a change, and
/// a result that says it is `unfinished` claims nothing.
pub fn no_change_reason(structured: Option<&Value>) -> Option<String> {
    let data = structured?;
    if says_unfinished(Some(data)) || ShipRecord::read(Some(data)).is_ok() {
        return None;
    }
    let reason = data.get("no_change")?.get("reason")?.as_str()?;
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    (!reason.is_empty()).then_some(reason)
}

/// The record's object ids and the object type each must name; archond
/// resolves an abbreviated one in the run worktree before the record is read.
pub const RECORD_IDS: [(&str, &str); 2] = [("commit", "commit"), ("tree", "tree")];

/// Whether `id` is an abbreviated git object id, as `git rev-parse --short`
/// or `git commit` prints one: 7 or more hex digits, shorter than SHA-256.
pub fn is_abbreviated_id(id: &str) -> bool {
    let hex = id.bytes().all(|b| b.is_ascii_hexdigit());
    hex && (7..64).contains(&id.len()) && id.len() != 40
}

/// Whether git may resolve `id` to a longer object id in some worktree: 7 to
/// 63 hex digits. 40 is a full SHA-1 id, or abbreviates a SHA-256 one.
pub fn may_abbreviate(id: &str) -> bool {
    let hex = id.bytes().all(|b| b.is_ascii_hexdigit());
    hex && (7..64).contains(&id.len())
}

/// The record's `pr.title`, its whitespace folded to one line, and `pr.body`.
fn pr_text_of(data: &Value) -> Result<(String, String), RecordError> {
    let Some(pr) = data.get("pr").filter(|pr| pr.is_object()) else {
        return Err(RecordError::new(
            "pr",
            "`pr` is missing: it holds the pull request's `title` and `body`",
            "`\"pr\": {\"title\": \"fix(parser): handle empty input\", \"body\": \"…\"}`",
        ));
    };
    let text = |key: &str| pr.get(key).and_then(Value::as_str).unwrap_or("").trim();
    let title = text("title")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() || title.chars().count() > MAX_TITLE_CHARS {
        return Err(RecordError::new(
            "pr.title",
            format!("`pr.title` must be one line of 1 to {MAX_TITLE_CHARS} characters"),
            "a title in the repository's convention, such as \
             `\"fix(parser): handle empty input\"`",
        ));
    }
    if text("body").is_empty() {
        return Err(RecordError::new(
            "pr.body",
            "`pr.body` is empty: it describes the change and how it was verified",
            "a string with the approach, key files and the checks run with their results",
        ));
    }
    assert!(!title.contains('\n'), "a folded title is one line");
    Ok((title, text("body").to_owned()))
}

/// `data[key]` as a full git object id: 40 (SHA-1) or 64 (SHA-256) hex digits.
fn object_id(data: &Value, key: &'static str) -> Result<String, RecordError> {
    let id = data.get(key).and_then(Value::as_str).unwrap_or("").trim();
    let rev = match key {
        "commit" => "HEAD",
        "tree" => "HEAD^{tree}",
        other => panic!("a record has no object id {other:?}"),
    };
    let refused = |problem: String| {
        let expected = format!("`\"{key}\": \"<the 40 or 64 hex digits of git rev-parse {rev}>\"`");
        Err(RecordError::new(key, problem, expected))
    };
    if is_abbreviated_id(id) {
        return refused(format!(
            "`{key}` {id:?} names no single {key} in the run worktree (unknown or ambiguous): \
             give the full hash `git rev-parse` prints"
        ));
    }
    let full = matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit());
    if !full {
        return refused(format!(
            "`{key}` must be the full hash `git rev-parse` prints, got {id:?}"
        ));
    }
    Ok(id.to_ascii_lowercase())
}

/// The delivery of one run, asked of the daemon once its last stage passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipPlan {
    /// The stage whose latest pass carries `record`.
    pub record_stage: String,
    pub record: ShipRecord,
    /// The pull request body: the record's, then what Archon adds
    /// (`pr_text`); delivery ends it with [`pr_body`] under the repository's
    /// attribution policy as it stands then.
    pub body: String,
    /// The run's summary once it shipped, before the line saying where to.
    pub summary: String,
    /// The risk level the pull request is labelled with, and why.
    pub risk: crate::risk::Assessment,
    /// What the record stage shows of its change's outcome.
    #[serde(default)]
    pub evidence: crate::evidence::Evidence,
    /// The line Archon wrote for the review the record stage holds.
    pub review: Option<String>,
}

/// How a delivery ended; persisted by the daemon and fed back through
/// [`crate::RunDriver::on_shipped`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ShipOutcome {
    /// `commit` is on the run branch and, in `pr` mode, behind `pr_url`;
    /// `updated` when that pull request existed and `commit` was pushed into it.
    Shipped {
        commit: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr_url: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        updated: bool,
        /// How risk labelling went, plus the full body if shortened for GitHub;
        /// kept in the run summary, never a reason the delivery failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        risk: Option<String>,
    },
    /// Nothing more is delivered; `error` says exactly why.
    Failed { error: String },
}

impl ShipOutcome {
    /// Risk labelling and any unabridged body, then where the run shipped.
    pub fn lines(&self) -> Option<String> {
        let line = self.line()?;
        match self {
            Self::Shipped {
                risk: Some(risk), ..
            } => {
                assert!(risk.starts_with("RISK: "), "a risk labelling report");
                Some(format!("{risk}\n{line}"))
            }
            _ => Some(line),
        }
    }

    /// The line saying where a shipped run went.
    pub fn line(&self) -> Option<String> {
        match self {
            Self::Shipped {
                commit,
                pr_url: Some(url),
                updated: true,
                ..
            } => {
                let pr = archon_core::pull_request::PullRequestRef::from_url(url);
                let number = pr.map_or_else(|| url.clone(), |pr| pr.number.to_string());
                Some(format!("SHIPPED: updated #{number} to {commit} ({url})"))
            }
            Self::Shipped {
                commit,
                pr_url: Some(url),
                updated: false,
                ..
            } => Some(format!("SHIPPED: {url} (commit {commit})")),
            Self::Shipped {
                commit,
                pr_url: None,
                ..
            } => Some(format!("SHIPPED: commit {commit} on the run branch")),
            Self::Failed { .. } => None,
        }
    }
}

/// What Archon adds to a pull request body below the record's own text.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct BodyAdditions<'a> {
    /// The verified review and the item whose stage summary holds its full list.
    pub review: Option<(&'a Evidence, &'a str, &'a str)>,
    /// The stages that passed after the record stage, with their summaries.
    pub later: &'a [(&'a str, &'a str)],
    /// The change report's summary.
    pub report: Option<&'a str>,
}

/// The pull request text a run delivers: `record`'s, then `added` under
/// headings of its own, each part cut to leave room below GitHub's limit.
pub(crate) fn pr_text(record: &ShipRecord, added: BodyAdditions<'_>) -> String {
    use crate::gate::clip;
    use crate::layout::defused;

    let mut body = String::from("## Technical detail\n\n");
    if let Some((
        Evidence::Incomplete {
            reason,
            open_blockers,
        },
        item,
        stage,
    )) = added.review
    {
        let available = MAX_BODY_CHARS / 2 - body.len() - 2;
        body.push_str(&incomplete_for_pr(
            reason,
            open_blockers,
            (item, stage),
            available,
        ));
        body.push_str("\n\n");
    }
    let technical_budget = MAX_BODY_CHARS / 2 - body.chars().count();
    body.push_str(&clip(&defused(&record.body), technical_budget));
    if let Some((review, _, _)) = added.review
        && !matches!(review, Evidence::Incomplete { .. })
    {
        body.push_str(&format!(
            "\n\n{}",
            clip(&defused(&review.line()), MAX_BODY_CHARS / 12)
        ));
    }
    if !added.later.is_empty() {
        let stages: String = added.later.iter().map(stage_section).collect();
        let stages = clip(&defused(stages.trim_end()), MAX_BODY_CHARS / 5);
        body.push_str(&format!("\n\n## Review and verification\n{stages}"));
    }
    if let Some(report) = added.report.map(str::trim).filter(|r| !r.is_empty()) {
        let report = clip(&defused(report), MAX_BODY_CHARS / 5);
        body.push_str(&format!("\n\n## Change report\n\n{report}"));
    }
    debug_assert!(body.chars().count() < MAX_BODY_CHARS);
    body
}

fn incomplete_for_pr(
    reason: &str,
    open_blockers: &[String],
    (item, stage): (&str, &str),
    budget: usize,
) -> String {
    let header = format!(
        "REVIEW: incomplete: {reason}; open blocking findings: {}",
        open_blockers.len()
    );
    let mut full = header.clone();
    let mut size = full.chars().count();
    for finding in open_blockers {
        let line = crate::layout::defused(&finding.replace(['\r', '\n'], " "));
        size += 3 + line.chars().count();
        if size > budget {
            break;
        }
        full.push_str("\n- ");
        full.push_str(&line);
    }
    if size <= budget {
        return full;
    }
    let mut text = format!("{header}\nFull findings: `archon queue show {item} --full`.");
    let findings: Vec<_> = open_blockers
        .iter()
        .map(|finding| finding.split_once(": ").unwrap_or((finding, "")))
        .collect();
    let room = budget.saturating_sub(text.chars().count());
    let ids_size: usize = findings.iter().map(|(id, _)| id.chars().count() + 3).sum();
    if ids_size > room {
        if let Some(grouped) = grouped_ids(&findings, room) {
            text.push_str(&grouped);
        } else {
            text.push_str(&format!("\nAll open IDs and descriptions: `archon --json queue show {item} | jq -r '.stages[] | select(.id == \"{stage}\") | .structured.review.open_blockers[]'`."));
        }
        return text;
    }
    let width = (room - ids_size) / findings.len().max(1);
    for (id, description) in findings {
        text.push_str(&format!("\n- {id}"));
        if width > 2 {
            text.push_str(": ");
            text.extend(
                crate::layout::defused(description)
                    .chars()
                    .take(width - 2)
                    .map(|c| if matches!(c, '\r' | '\n') { ' ' } else { c }),
            );
        }
    }
    text
}

fn grouped_ids(findings: &[(&str, &str)], room: usize) -> Option<String> {
    use std::collections::BTreeMap;
    use std::fmt::Write;

    let mut owners = BTreeMap::<&str, Vec<usize>>::new();
    for &(id, _) in findings {
        let (owner, number) = id.rsplit_once(':')?;
        owners.entry(owner).or_default().push(number.parse().ok()?);
    }
    let mut text = String::new();
    for (owner, numbers) in &mut owners {
        numbers.sort_unstable();
        let mut ranges = numbers.iter().copied().peekable();
        write!(text, "\n- {owner}:").expect("writing to a String");
        while let Some(start) = ranges.next() {
            let mut end = start;
            while ranges.next_if(|n| end.checked_add(1) == Some(*n)).is_some() {
                end += 1;
            }
            write!(text, "{start}").expect("writing to a String");
            if end != start {
                write!(text, "–{end}").expect("writing to a String");
            }
            if ranges.peek().is_some() {
                text.push_str(", ");
            }
        }
    }
    if text.chars().count() <= room {
        return Some(text);
    }
    // Each hex digit encodes four consecutive ordinals, least significant bit first.
    text = "\nOpen ID masks (hex, bit 0 of digit 1 is ID 1):".to_owned();
    for (owner, numbers) in owners {
        let digits = numbers.last()?.div_ceil(4);
        if digits > room || numbers.first() == Some(&0) {
            return None;
        }
        let mut mask = vec![0u8; digits];
        for n in numbers {
            mask[(n - 1) / 4] |= 1 << ((n - 1) % 4);
        }
        write!(text, "\n- {owner}: ").expect("writing to a String");
        text.extend(
            mask.into_iter()
                .map(|bits| char::from_digit(bits.into(), 16).unwrap()),
        );
    }
    (text.chars().count() <= room).then_some(text)
}

/// The pull request body archond sends: `text` from [`ShipPlan::body`], then
/// `item`'s line where the repository's `attribution` policy keeps it.
pub fn pr_body(text: &str, item: &str, attribution: Attribution) -> String {
    assert!(!item.is_empty(), "every run belongs to an item");
    assert!(!text.trim().is_empty(), "a ship record has a body");
    let body = match attribution {
        Attribution::ItemId => format!("{text}\n\nArchon item: {item}\n"),
        Attribution::None => format!("{text}\n"),
    };
    debug_assert!(body.chars().count() <= MAX_BODY_CHARS);
    body
}

/// The lines of `text` that attribute it to a model or a tool: a
/// `Co-Authored-By:` trailer or a `Generated with` footer, each trimmed.
/// A line is matched from its start, past leading space and emoji, so prose
/// that mentions such a line in passing or in backticks is not one. The
/// trailer is matched as git parses it (`Co-Authored-By :x` too); the footer
/// phrase must end a word, so "Generated without" is prose.
pub fn attribution_lines(text: &str) -> Vec<&str> {
    fn after<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
        let rest = line.get(prefix.len()..)?;
        line[..prefix.len()]
            .eq_ignore_ascii_case(prefix)
            .then_some(rest)
    }
    let is_trailer = |line: &str| {
        after(line, "co-authored-by")
            .is_some_and(|rest| rest.trim_start_matches([' ', '\t']).starts_with(':'))
    };
    let is_footer = |line: &str| {
        after(line, "generated with")
            .is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_alphanumeric()))
    };
    let found: Vec<&str> = text
        .lines()
        .map(|line| line.trim_start_matches(|c: char| c.is_whitespace() || !c.is_ascii()))
        .filter(|line| is_trailer(line) || is_footer(line))
        .map(str::trim_end)
        .collect();
    debug_assert!(found.iter().all(|line| !line.contains('\n')));
    found
}

fn stage_section((stage, summary): &(&str, &str)) -> String {
    format!("\n### `{stage}`\n\n{}\n", summary.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const TREE: &str = "89abcdef0123456789abcdef0123456789abcdef";

    fn record() -> Value {
        json!({"commit": COMMIT, "tree": TREE, "checks": ["cargo test", 7],
            "pr": {"title": "  fix(parser): handle\n empty input ", "body": "Why and how.\n"}})
    }

    #[test]
    fn a_record_names_the_commit_the_tree_and_the_pull_request() {
        let read = ShipRecord::read(Some(&record())).unwrap();
        assert_eq!((read.commit.as_str(), read.tree.as_str()), (COMMIT, TREE));
        assert_eq!(read.title, "fix(parser): handle empty input");
        assert_eq!(read.body, "Why and how.");
        assert_eq!(read.checks, ["cargo test"], "only listed commands are kept");
        assert_eq!(read.summary, None, "no summary given");
        let summed = json!({"commit": COMMIT, "tree": TREE, "pr": {"title": "t", "body": "b",
            "summary": "  made X happen. before: A, now: B.  "}});
        let summary = ShipRecord::read(Some(&summed)).unwrap().summary;
        assert_eq!(
            summary.as_deref(),
            Some("made X happen. before: A, now: B.")
        );
        let long = json!({"pr": {"summary": "s".repeat(MAX_SUMMARY_CHARS + 1)}});
        let cut = pr_summary(Some(&long)).unwrap();
        assert!(
            cut.ends_with("[… truncated by Archon]"),
            "the cut is told: {cut}"
        );
        assert_eq!(pr_summary(Some(&json!({"pr": {"summary": " "}}))), None);
        let upper = json!({"commit": COMMIT.to_uppercase(), "tree": TREE,
            "pr": {"title": "t", "body": "b"}});
        assert_eq!(ShipRecord::read(Some(&upper)).unwrap().commit, COMMIT);
    }

    fn refusal(structured: Option<&Value>) -> String {
        ShipRecord::read(structured).unwrap_err().to_string()
    }

    #[test]
    fn a_record_that_cannot_be_shipped_says_what_is_wrong() {
        assert!(refusal(None).contains("structured"));
        let without = |key: &str| {
            let mut data = record();
            data.as_object_mut().unwrap().remove(key);
            refusal(Some(&data))
        };
        assert!(without("commit").contains("`commit`"));
        assert!(without("tree").contains("`tree`"));
        assert!(without("pr").contains("`pr` is missing"));
        for (pr, why) in [
            (json!({"title": " ", "body": "b"}), "`pr.title`"),
            (json!({"title": "t".repeat(257), "body": "b"}), "`pr.title`"),
            (json!({"title": "t", "body": " \n"}), "`pr.body`"),
        ] {
            let mut data = record();
            data["pr"] = pr;
            let refused = refusal(Some(&data));
            assert!(refused.contains(why), "{refused}");
        }
        let mut short = record();
        short["tree"] = json!("89abcde");
        let refused = refusal(Some(&short));
        assert!(
            refused.contains("names no single tree") && refused.contains("full hash"),
            "an abbreviation left unresolved: {refused}"
        );
        short["tree"] = json!("89abcd");
        let refused = refusal(Some(&short));
        assert!(refused.contains("must be the full hash"), "{refused}");
    }

    #[test]
    fn a_record_that_says_it_is_unfinished_never_ships_nor_claims_no_change() {
        let mut unfinished = record();
        unfinished["unfinished"] = json!(true);
        let refused = ShipRecord::read(Some(&unfinished)).unwrap_err();
        assert_eq!(refused.field, "unfinished");
        assert_eq!(refused.remedy, Remedy::Work, "only more work answers it");
        assert!(says_unfinished(Some(&unfinished)));
        unfinished["no_change"] = json!({"reason": "nothing left to do"});
        assert_eq!(no_change_reason(Some(&unfinished)), None);

        let mut finished = record();
        finished["unfinished"] = json!(false);
        assert!(
            ShipRecord::read(Some(&finished)).is_ok(),
            "false is finished"
        );
        assert!(!says_unfinished(Some(&finished)));
        finished["unfinished"] = json!("true");
        assert!(!says_unfinished(Some(&finished)), "only the boolean counts");
        assert!(!says_unfinished(None));
    }

    #[test]
    fn an_abbreviated_id_is_seven_to_sixty_three_hex_digits_but_not_forty() {
        for short in ["a1b2c3d", "A1B2C3D4", &COMMIT[..39], &"f".repeat(63)] {
            assert!(is_abbreviated_id(short), "{short}");
        }
        for not in ["a1b2c3", COMMIT, &"f".repeat(64), "a1b2c3g", "", "HEAD~1"] {
            assert!(!is_abbreviated_id(not), "{not}");
        }
    }

    #[test]
    fn forty_hex_digits_may_abbreviate_a_sha256_id() {
        for id in ["a1b2c3d", COMMIT, &"f".repeat(63)] {
            assert!(may_abbreviate(id), "{id}");
        }
        for not in ["a1b2c3", &"f".repeat(64), "a1b2c3g", ""] {
            assert!(!may_abbreviate(not), "{not}");
        }
    }

    #[test]
    fn oversized_review_ids_preserve_each_owners_ranges_and_gaps() {
        let findings: Vec<_> = (1..=99)
            .chain([101])
            .map(|n| format!("agt_primary:{n}: multiline finding\n- consequence: details"))
            .collect();
        let compressed = incomplete_for_pr("round cap", &findings, ("qi_test", "st_test"), 220);
        assert!(
            compressed.starts_with("REVIEW: incomplete: round cap; open blocking findings: 100")
        );
        assert!(compressed.contains("agt_primary:1–99, 101"), "{compressed}");
        assert!(compressed.contains("archon queue show"));
        assert!(compressed.len() <= 220);
    }

    #[test]
    fn sparse_ids_fit_as_a_lossless_mask_when_ranges_overflow() {
        let findings: Vec<_> = (1..=4000)
            .step_by(2)
            .map(|n| format!("agt_primary:{n}"))
            .collect();
        let ids: Vec<_> = findings.iter().map(|id| (id.as_str(), "")).collect();
        let grouped = grouped_ids(&ids, 1100).unwrap();
        let (_, mask) = grouped.split_once("- agt_primary: ").unwrap();
        assert_eq!(mask, "5".repeat(1000));
        assert!(grouped.chars().count() <= 1100);
    }

    #[test]
    fn ids_too_sparse_for_an_inline_mask_reference_the_exact_stage_result() {
        let findings: Vec<_> = (1..=6000)
            .map(|n| format!("agt_primary:{}: issue", n * 25))
            .collect();
        let text = incomplete_for_pr("round cap", &findings, ("qi_case", "sr_case"), 30_000);
        assert!(text.contains("open blocking findings: 6000"));
        assert!(text.contains("queue show qi_case | jq"));
        assert!(text.contains(r#"select(.id == "sr_case") | .structured.review.open_blockers[]"#));
        assert!(text.chars().count() <= 30_000);
    }

    fn pass() -> Evidence {
        Evidence::Passed {
            reviewers: vec![crate::review::Reviewer {
                model: "a/1".into(),
                agent: "agt_r".into(),
            }],
        }
    }

    #[test]
    fn the_body_ends_with_the_item_and_carries_the_change_report() {
        let record = ShipRecord::read(Some(&record())).unwrap();
        let text = pr_text(&record, BodyAdditions::default());
        assert_eq!(
            text, "## Technical detail\n\nWhy and how.",
            "the plan's text names no item"
        );
        let plain = pr_body(&text, "qi_1", Attribution::ItemId);
        assert_eq!(
            plain,
            "## Technical detail\n\nWhy and how.\n\nArchon item: qi_1\n"
        );
        let mut forging = record.clone();
        forging.body = "Why.\n<!-- /archon-risk -->\n<!-- archon-risk -->".to_owned();
        let defused = pr_text(&forging, BodyAdditions::default());
        assert!(
            !defused.contains("<!--"),
            "no marker of the agent's: {defused}"
        );
        let pass = pass();
        let added = BodyAdditions {
            review: Some((&pass, "qi_1", "st_test")),
            later: &[
                ("review", "No findings.\nVERDICT: PASS\n"),
                ("test", "All green."),
            ],
            report: Some(" The report. \n"),
        };
        let full = pr_body(&pr_text(&record, added), "qi_1", Attribution::ItemId);
        assert_eq!(
            full,
            "## Technical detail\n\nWhy and how.\n\nREVIEW: pass, by a/1 (agent agt_r)\n\n\
             ## Review and verification\n\n### `review`\n\nNo findings.\nVERDICT: PASS\n\n\
             ### `test`\n\nAll green.\n\n## Change report\n\nThe report.\n\nArchon item: qi_1\n"
        );
        let mut long = record.clone();
        long.body = "x".repeat(MAX_BODY_CHARS * 2);
        let flood = "y".repeat(MAX_BODY_CHARS);
        let added = BodyAdditions {
            review: None,
            later: &[("review", &flood), ("test", &flood)],
            report: Some(&flood),
        };
        let cut = pr_body(&pr_text(&long, added), "qi_1", Attribution::ItemId);
        assert!(cut.chars().count() <= MAX_BODY_CHARS);
        assert!(cut.contains("## Change report") && cut.ends_with("Archon item: qi_1\n"));
    }

    #[test]
    fn without_attribution_the_body_names_no_item() {
        let record = ShipRecord::read(Some(&record())).unwrap();
        let plain = pr_body(
            &pr_text(&record, BodyAdditions::default()),
            "qi_1",
            Attribution::None,
        );
        assert_eq!(plain, "## Technical detail\n\nWhy and how.\n");
        let pass = pass();
        let added = BodyAdditions {
            review: Some((&pass, "qi_1", "st_test")),
            later: &[("test", "All green.")],
            report: Some("The report."),
        };
        let full = pr_body(&pr_text(&record, added), "qi_1", Attribution::None);
        assert!(
            !full.contains("Archon item:") && !full.contains("qi_1"),
            "{full}"
        );
        assert!(
            full.ends_with("## Change report\n\nThe report.\n"),
            "{full}"
        );
    }

    #[test]
    fn attribution_lines_are_the_trailers_and_footers_not_mentions() {
        let body = "Why.\n\n\u{1f916} Generated with [Claude Code](https://claude.com/claude-code)\n\n\
                    Co-Authored-By: Claude <noreply@anthropic.com>  \n  co-authored-by: x <y>\n\
                    Refuses `Generated with` lines; nothing was Generated with care.\n\
                    > Generated with quotes is prose.";
        assert_eq!(
            attribution_lines(body),
            [
                "Generated with [Claude Code](https://claude.com/claude-code)",
                "Co-Authored-By: Claude <noreply@anthropic.com>",
                "co-authored-by: x <y>",
            ]
        );
        assert!(attribution_lines("Why and how.\nCo-authored by people.").is_empty());
        assert_eq!(
            attribution_lines(
                "Co-Authored-By:Claude <c@a>\nCo-authored-by\t: x <y>\nCo-authored-byline"
            ),
            ["Co-Authored-By:Claude <c@a>", "Co-authored-by\t: x <y>"],
            "every trailer git parses, glued to its value or spaced from its colon"
        );
        let prose = "Generated without changing the public API.\nGenerated within budget.";
        assert!(attribution_lines(prose).is_empty(), "words, not the footer");
        assert_eq!(
            attribution_lines("Generated with: a tool"),
            ["Generated with: a tool"]
        );
        assert!(attribution_lines("").is_empty());
    }

    #[test]
    fn an_outcome_round_trips_and_says_where_it_shipped() {
        let pr = ShipOutcome::Shipped {
            commit: COMMIT.into(),
            pr_url: Some("https://github.com/o/r/pull/7".into()),
            updated: false,
            risk: None,
        };
        let text = serde_json::to_string(&pr).unwrap();
        assert!(!text.contains("updated"), "{text}");
        assert_eq!(serde_json::from_str::<ShipOutcome>(&text).unwrap(), pr);
        assert!(
            pr.line()
                .unwrap()
                .starts_with("SHIPPED: https://github.com/o/r/pull/7")
        );
        let updated = ShipOutcome::Shipped {
            commit: COMMIT.into(),
            pr_url: Some("https://github.com/o/r/pull/7".into()),
            updated: true,
            risk: None,
        };
        let text = serde_json::to_string(&updated).unwrap();
        assert_eq!(serde_json::from_str::<ShipOutcome>(&text).unwrap(), updated);
        let line = updated.line().unwrap();
        assert!(
            line.starts_with(&format!("SHIPPED: updated #7 to {COMMIT}")),
            "{line}"
        );
        let local = ShipOutcome::Shipped {
            commit: COMMIT.into(),
            pr_url: None,
            updated: false,
            risk: None,
        };
        assert!(local.line().unwrap().contains("on the run branch"));
        let failed = ShipOutcome::Failed { error: "e".into() };
        assert_eq!(failed.line(), None);
    }
}
