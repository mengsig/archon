//! One GitHub issue per non-blocking review follow-up of a delivered pull
//! request, where `[review] follow_up_issues` is on. A fingerprint kept in
//! `kv` and marked in the issue body reuses an open issue. A failure is kept
//! on the item and told once; the delivery goes on either way.

use archon_core::config::FollowUpIssues;
use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::notify::NotificationKind;
use archon_core::repo::{GH_HOST, Repo};
use archon_core::run::PipelineRun;
use archon_pipeline::review::CapFindings;
use archon_pipeline::review::roles::{CARRIED_SCOPE_NOTE, ReviewBudgetLedger, RoleRecordKind};
use archon_pipeline::ship::MAX_BODY_CHARS;
use archon_queue::Store;
use sha2::{Digest, Sha256};

use super::super::gh::{self, PullRequest};
use super::review_cap;
use crate::context::DaemonContext;
use crate::gh_account::Token;

mod scrub;

const LABEL: &str = "archon-follow-up";
/// `kv`: `follow_up_issue:<repo>:<fingerprint>` → the URL of its latest issue.
const ISSUE_PREFIX: &str = "follow_up_issue:";
/// `kv`: `follow_up_issue_pr:<repo>:<number>:<fingerprint>` → the issue a pull
/// request links, which it keeps when shipped again, open or closed.
const PR_ISSUE_PREFIX: &str = "follow_up_issue_pr:";
/// `kv`: `follow_up_issue_error:<item>` → why its last filing fell short.
const ERROR_PREFIX: &str = "follow_up_issue_error:";
/// `kv`: `follow_up_issue_told:<run>`, set with the notification.
const TOLD_PREFIX: &str = "follow_up_issue_told:";
const MAX_TITLE_CHARS: usize = 120;

/// One follow-up as an issue states it, every text of it scrubbed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    category: String,
    path: Option<String>,
    line: Option<u32>,
    summary: String,
    verdict: String,
}

/// Whether `repo`'s follow-ups are filed as issues.
pub(super) fn enabled(ctx: &DaemonContext, repo: &Repo) -> bool {
    let book = crate::settings::mirror(ctx);
    let (set, _) = archon_core::settings::follow_up_issues(
        book.repos.get(&repo.id),
        &book.global,
        &ctx.config,
    );
    set == FollowUpIssues::On
}

/// Why `item`'s last delivery left a follow-up without an issue, if it did.
pub(crate) fn recorded_error(
    store: &Store,
    item: &QueueItemId,
) -> Result<Option<String>, ArchonError> {
    store.kv_get(&format!("{ERROR_PREFIX}{item}"))
}

/// File `cap`'s follow-ups and link them in `pr`'s body, which is returned
/// as it now reads. Only a store failure is an error.
pub(super) async fn file(
    ctx: &DaemonContext,
    repo: &Repo,
    run: &PipelineRun,
    mut pr: PullRequest,
    cap: &CapFindings,
) -> Result<PullRequest, ArchonError> {
    if cap.follow_ups.is_empty() || !enabled(ctx, repo) || pr.identity().host != GH_HOST {
        return Ok(pr);
    }
    let _one_at_a_time = ctx.coordination.follow_up_issues.lock().await;
    let mut links = Vec::new();
    let mut failures = Vec::new();
    match gh::token(&ctx.config.github.binary, repo).await {
        Ok(token) => {
            let ledger = super::super::review::budget::load(&*ctx.store.lock().await, &run.item)?;
            let roots = scrub::Roots::new(ctx, repo, run);
            let clean = |text: &str| roots.scrub(&redacted(token.as_ref(), text));
            for finding in findings(&cap.follow_ups, &ledger, &clean) {
                match file_one(ctx, repo, run, &pr, &finding).await {
                    Ok(url) => links.push((url, finding.summary)),
                    Err(error) if error.is_store() => return Err(error),
                    Err(error) => failures.push(clean(&error.to_string())),
                }
            }
            let accounted = links.len() + failures.len();
            assert_eq!(accounted, cap.follow_ups.len(), "each is filed or reported");
        }
        Err(error) => failures.push(error.to_string()),
    }
    if !links.is_empty() {
        match link(ctx, repo, run, &pr, &links).await {
            Ok(body) => pr.body = body,
            Err(error) if error.is_store() => return Err(error),
            Err(error) => failures.push(format!("linking them in the body: {error}")),
        }
    }
    record(ctx, run, &pr.url, cap.follow_ups.len(), &failures).await?;
    Ok(pr)
}

/// `cap` as it may be published: every review line redacted and scrubbed.
pub(super) async fn scrubbed(
    ctx: &DaemonContext,
    repo: &Repo,
    run: &PipelineRun,
    cap: &CapFindings,
) -> Result<CapFindings, ArchonError> {
    let token = gh::token(&ctx.config.github.binary, repo).await?;
    let roots = scrub::Roots::new(ctx, repo, run);
    let clean = |lines: &[String]| -> Vec<String> {
        lines
            .iter()
            .map(|line| roots.scrub(&redacted(token.as_ref(), line)))
            .collect()
    };
    let shown = CapFindings {
        blockers: clean(&cap.blockers),
        follow_ups: clean(&cap.follow_ups),
        ..*cap
    };
    assert_eq!(shown.blockers.len(), cap.blockers.len(), "no blocker lost");
    assert_eq!(shown.follow_ups.len(), cap.follow_ups.len(), "none lost");
    Ok(shown)
}

fn redacted(token: Option<&Token>, text: &str) -> String {
    token.map_or_else(|| text.to_owned(), |token| token.redact(text))
}

/// Each follow-up line as a finding: from the role review that raised it, else
/// the line itself, which names no place.
fn findings(
    lines: &[String],
    ledger: &ReviewBudgetLedger,
    clean: &impl Fn(&str) -> String,
) -> Vec<Finding> {
    let found: Vec<Finding> = lines
        .iter()
        .map(|line| role_finding(line, ledger, clean).unwrap_or_else(|| plain_finding(line, clean)))
        .collect();
    assert_eq!(found.len(), lines.len(), "no follow-up is dropped");
    assert!(found.iter().all(|f| !f.category.is_empty()));
    found
}

/// The latest ledger finding that renders as `line` (see `recommendation_lines`).
fn role_finding(
    line: &str,
    ledger: &ReviewBudgetLedger,
    clean: &impl Fn(&str) -> String,
) -> Option<Finding> {
    ledger.records.iter().rev().find_map(|record| {
        // A policy-refused pass keeps its findings, which the gate publishes as follow-ups.
        let (findings, outcome) = match &record.kind {
            RoleRecordKind::Verdict {
                outcome, findings, ..
            } => (findings, outcome.to_string()),
            RoleRecordKind::PolicyRefused { findings, .. } => {
                (findings, "accepted, refused by review policy".to_owned())
            }
            RoleRecordKind::Infra { .. } => return None,
        };
        let raised = findings
            .iter()
            .find(|f| format!("{}: {}", f.id, f.display_line()) == line)?;
        let (path, at) = raised.path_and_line();
        let role = raised.role.as_str();
        // A finding the carried review scope freed dedupes with the same one unfreed.
        let summary = raised
            .summary
            .strip_prefix(CARRIED_SCOPE_NOTE)
            .unwrap_or(&raised.summary);
        Some(Finding {
            category: raised.category.clone().unwrap_or_else(|| role.to_owned()),
            path: path.map(clean),
            line: at,
            summary: clean(summary.trim()),
            verdict: format!("non-blocking; {role} verdict {outcome}"),
        })
    })
}

fn plain_finding(line: &str, clean: &impl Fn(&str) -> String) -> Finding {
    let summary = line.split_once(": ").map_or(line, |(_, rest)| rest);
    Finding {
        category: "review".into(),
        path: None,
        line: None,
        summary: clean(summary),
        verdict: "non-blocking review follow-up".into(),
    }
}

/// Repository, category, path and the summary's words; not the line, which
/// moves as the code around it does.
fn fingerprint(slug: &str, finding: &Finding) -> String {
    assert!(slug.contains('/'), "an owner/name repository");
    let words: Vec<String> = finding
        .summary
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    let parts = [
        &slug.to_lowercase(),
        &finding.category,
        finding.path.as_deref().unwrap_or_default(),
        &words.join(" "),
    ];
    let hex: String = Sha256::digest(parts.join("\0").as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(hex.len(), 64, "a SHA-256 in hex");
    hex
}

fn marker(fingerprint: &str) -> String {
    format!("<!-- {LABEL}:{fingerprint} -->")
}

fn issue_text(
    finding: &Finding,
    fingerprint: &str,
    pr: &str,
    item: &QueueItemId,
) -> (String, String) {
    let one_line = finding
        .summary
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let title: String = format!("Follow-up: {one_line}")
        .chars()
        .take(MAX_TITLE_CHARS)
        .collect();
    let quoted: String = finding
        .summary
        .lines()
        .map(|l| format!("    {l}\n"))
        .collect();
    let location = match (&finding.path, finding.line) {
        (Some(path), Some(line)) => format!("`{path}:{line}`"),
        (Some(path), None) => format!("`{path}`"),
        (None, _) => "not given".to_owned(),
    };
    let body = format!(
        "{}\n\nNon-blocking review follow-up.\n\n{quoted}\n- Location: {location}\n\
         - Pull request: {pr}\n- Item: {item}\n- Reviewer verdict: {}\n",
        marker(fingerprint),
        finding.verdict
    );
    assert!(body.starts_with("<!-- "), "the marker leads");
    (title, body.chars().take(MAX_BODY_CHARS).collect())
}

/// The URL of the issue for `finding`: the one `pr` already links, else the one
/// on record or marked on GitHub while open, else a new one.
async fn file_one(
    ctx: &DaemonContext,
    repo: &Repo,
    run: &PipelineRun,
    pr: &PullRequest,
    finding: &Finding,
) -> Result<String, ArchonError> {
    let slug = pr.identity().repository;
    let issues = Issues {
        binary: &ctx.config.github.binary,
        repo,
        slug: &slug,
    };
    let print = fingerprint(&slug, finding);
    let lower = slug.to_lowercase();
    let key = format!("{ISSUE_PREFIX}{lower}:{print}");
    let number = pr.identity().number;
    let pr_key = format!("{PR_ISSUE_PREFIX}{lower}:{number}:{print}");
    let (linked, recorded) = {
        let store = ctx.store.lock().await;
        (store.kv_get(&pr_key)?, store.kv_get(&key)?)
    };
    if let Some(url) = linked {
        return Ok(url);
    }
    let open = match recorded {
        Some(url) if issues.is_open(&url).await? => Some(url),
        _ => issues.marked(&marker(&print)).await?,
    };
    let url = match open {
        Some(url) => url,
        None => {
            let (title, body) = issue_text(finding, &print, &pr.url, &run.item);
            issues.create_label().await?;
            issues.create(&title, &body).await?
        }
    };
    assert!(url.starts_with("https://"), "an issue to link");
    let mut store = ctx.store.lock().await;
    store.kv_set(&key, &url)?;
    store.kv_set(&pr_key, &url)?;
    Ok(url)
}

/// The issues of one github.com repository, through `gh api`.
struct Issues<'a> {
    binary: &'a std::path::Path,
    repo: &'a Repo,
    slug: &'a str,
}

impl Issues<'_> {
    async fn api(&self, args: &[&str], input: Option<&str>) -> Result<gh::Ran, ArchonError> {
        assert!(!args.is_empty(), "an API call names what it asks");
        let mut full = vec!["api", "--hostname", GH_HOST];
        full.extend_from_slice(args);
        gh::run(self.binary, self.repo, &full, input).await
    }

    async fn is_open(&self, url: &str) -> Result<bool, ArchonError> {
        let number = issue_number(url, self.slug)
            .ok_or_else(|| ArchonError::Corrupt(format!("recorded issue URL: {url}")))?;
        let endpoint = format!("repos/{}/issues/{number}", self.slug);
        let ran = self.api(&[&endpoint, "--jq", ".state"], None).await?;
        Ok(gh::succeeded(ran, "gh api read a follow-up issue")?.trim() == "open")
    }

    /// The open issue whose body starts with `marker`, if there is one.
    async fn marked(&self, marker: &str) -> Result<Option<String>, ArchonError> {
        assert!(marker.starts_with("<!-- "), "a body marker");
        let query = format!(
            "repos/{}/issues?state=open&labels={LABEL}&per_page=100",
            self.slug
        );
        let filter = format!(
            ".[] | select(.pull_request == null and ((.body // \"\") | startswith({marker:?}))) | .html_url"
        );
        let ran = self
            .api(&["--paginate", &query, "--jq", &filter], None)
            .await?;
        let listed = gh::succeeded(ran, "gh api list follow-up issues")?;
        marked_url(&listed, self.slug)
    }

    async fn create_label(&self) -> Result<(), ArchonError> {
        let endpoint = format!("repos/{}/labels", self.slug);
        let label = serde_json::json!({
            "name": LABEL,
            "color": "c5def5",
            "description": "Non-blocking review follow-up filed by Archon",
        });
        let args = ["--method", "POST", &endpoint, "--input", "-"];
        let ran = self.api(&args, Some(&label.to_string())).await?;
        if !ran.ok && ran.stdout.contains("already_exists") {
            return Ok(());
        }
        gh::succeeded(ran, "gh api create the follow-up label").map(drop)
    }

    async fn create(&self, title: &str, body: &str) -> Result<String, ArchonError> {
        assert!(!title.is_empty() && !body.is_empty(), "an issue says what");
        let endpoint = format!("repos/{}/issues", self.slug);
        let issue = serde_json::json!({"title": title, "body": body, "labels": [LABEL]});
        let args = [
            "--method",
            "POST",
            &endpoint,
            "--input",
            "-",
            "--jq",
            ".html_url",
        ];
        let ran = self.api(&args, Some(&issue.to_string())).await?;
        let url = gh::succeeded(ran, "gh api create a follow-up issue")?;
        let url = url.trim();
        if issue_number(url, self.slug).is_none() {
            return Err(ArchonError::Protocol(format!(
                "GitHub returned no follow-up issue URL: {url}"
            )));
        }
        Ok(url.to_owned())
    }
}

/// The first URL the marker lookup `listed`, refused unless it is an issue of
/// `slug`, as a created or reused one is.
fn marked_url(listed: &str, slug: &str) -> Result<Option<String>, ArchonError> {
    let Some(url) = listed.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return Ok(None);
    };
    if issue_number(url, slug).is_none() {
        return Err(ArchonError::Protocol(format!(
            "GitHub listed a follow-up issue outside {slug}: {url}"
        )));
    }
    assert!(!url.contains(char::is_whitespace), "one URL");
    Ok(Some(url.to_owned()))
}

/// The number of `url` when it is an issue of `slug` on github.com. GitHub
/// names hosts and repositories case-insensitively and returns their own case.
fn issue_number(url: &str, slug: &str) -> Option<u64> {
    assert!(slug.split('/').count() == 2, "a slug is owner/repo: {slug}");
    let (host, path) = url.strip_prefix("https://")?.split_once('/')?;
    let (owner, rest) = path.split_once('/')?;
    let (name, number) = rest.split_once("/issues/")?;
    let named = format!("{owner}/{name}");
    if !host.eq_ignore_ascii_case(GH_HOST) || !named.eq_ignore_ascii_case(slug) {
        return None;
    }
    let digits = number.bytes().all(|b| b.is_ascii_digit());
    if number.is_empty() || !digits || number.starts_with('0') {
        return None;
    }
    let number: u64 = number.parse().ok()?;
    assert!(number > 0, "an issue number is positive");
    Some(number)
}

/// Replace `pr`'s section for the run's item with `links`; the new body.
async fn link(
    ctx: &DaemonContext,
    repo: &Repo,
    run: &PipelineRun,
    pr: &PullRequest,
    links: &[(String, String)],
) -> Result<String, ArchonError> {
    assert!(!links.is_empty(), "a section lists an issue");
    let binary = &ctx.config.github.binary;
    let shown = gh::view_headed(binary, repo, &pr.url).await?.pr.body;
    let start = format!("<!-- {LABEL}-links:{} -->", run.item);
    let end = format!("<!-- /{LABEL}-links:{} -->", run.item);
    let listed: String = links
        .iter()
        .map(|(url, summary)| {
            let short: String = summary
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(MAX_TITLE_CHARS)
                .collect();
            format!("- {url} `{}`\n", short.replace('`', "'"))
        })
        .collect();
    let kept = review_cap::without(&shown, &start, &end);
    let body = format!(
        "{}\n\n{start}\n### Follow-up issues\n\n{listed}{end}\n",
        kept.trim_end()
    );
    if body.chars().count() > MAX_BODY_CHARS {
        return Err(ArchonError::Invalid(
            "the pull request body has no room for the issue links".into(),
        ));
    }
    let args = ["pr", "edit", &pr.url, "--body-file", "-"];
    let ran = gh::run(binary, repo, &args, Some(&body)).await?;
    gh::succeeded(ran, "gh pr edit")?;
    assert!(body.contains(&start) && body.ends_with(&format!("{end}\n")));
    Ok(body)
}

/// Keep what fell short on the item and tell it once per run; clear the
/// record when nothing did.
async fn record(
    ctx: &DaemonContext,
    run: &PipelineRun,
    pr: &str,
    follow_ups: usize,
    failures: &[String],
) -> Result<(), ArchonError> {
    assert!(follow_ups > 0, "only a filing is recorded");
    let key = format!("{ERROR_PREFIX}{}", run.item);
    let mut store = ctx.store.lock().await;
    let Some(first) = failures.first() else {
        return store.kv_delete(&key);
    };
    let why = format!(
        "{} failure(s) filing issues for {follow_ups} review follow-up(s), which stay listed \
         in {pr}: {first}",
        failures.len()
    );
    tracing::warn!(run = %run.id, %why, "follow-up issues not filed");
    let told = format!("{TOLD_PREFIX}{}", run.id);
    if store.kv_get(&told)?.is_some() {
        return store.kv_set(&key, &why);
    }
    let entry = super::super::finish::notification(
        NotificationKind::Outcome,
        &why,
        Some(&run.item),
        Some(&run.id),
    );
    store.append_feed_with_kv(entry, archon_core::now(), &[(&told, "1"), (&key, &why)])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use archon_pipeline::review::roles::{
        RoleFinding, RoleOutcome, RoleReviewRecord, VerificationRole,
    };

    fn finding(path: &str, line: u32, summary: &str) -> Finding {
        Finding {
            category: "code_reviewer".into(),
            path: Some(path.into()),
            line: Some(line),
            summary: summary.into(),
            verdict: "non-blocking".into(),
        }
    }

    #[test]
    fn a_fingerprint_ignores_the_line_case_and_punctuation_but_not_the_place() {
        let one = fingerprint("o/r", &finding("src/a.rs", 1, "Add a doc comment."));
        let same = fingerprint("O/R", &finding("src/a.rs", 90, "add  a doc-comment"));
        assert_eq!(one, same);
        for other in [
            fingerprint("o/other", &finding("src/a.rs", 1, "Add a doc comment.")),
            fingerprint("o/r", &finding("src/b.rs", 1, "Add a doc comment.")),
            fingerprint("o/r", &finding("src/a.rs", 1, "Remove the doc comment.")),
        ] {
            assert_ne!(one, other);
        }
    }

    #[test]
    fn an_issue_url_matches_its_repository_whatever_the_case() {
        for url in [
            "https://github.com/mengsig/Archon/issues/7",
            "https://GitHub.com/MENGSIG/archon/issues/7",
            "https://github.com/mengsig/archon/issues/7",
        ] {
            assert_eq!(issue_number(url, "mengsig/archon"), Some(7), "{url}");
        }
        for url in [
            "https://github.com/mengsig/other/issues/7",
            "https://github.com/mengsig/archon/pull/7",
            "https://github.com/mengsig/archon/issues/07",
            "https://github.com/mengsig/archon/issues/",
            "https://github.com/mengsig/archon/issues/7x",
            "https://github.com/mengsig/archon/issues/+0",
            "https://github.com/mengsig/archon/issues/+00",
            "https://github.com/mengsig/archon/issues/+7",
            "https://github.com/mengsig/archon/issues/-7",
            "https://github.com/mengsig/archon/issues/0",
            "https://github.com/mengsig/archon/issues/99999999999999999999",
            "https://gitlab.com/mengsig/archon/issues/7",
            "http://github.com/mengsig/archon/issues/7",
            "https://github.com/mengsig/archon/extra/issues/7",
        ] {
            assert_eq!(issue_number(url, "mengsig/archon"), None, "{url}");
        }
    }

    #[test]
    fn a_marked_issue_must_be_one_of_the_repository() {
        assert_eq!(marked_url("\n", "o/r").unwrap(), None);
        let found = marked_url("https://github.com/O/R/issues/3\n", "o/r").unwrap();
        assert_eq!(found.as_deref(), Some("https://github.com/O/R/issues/3"));
        for listed in [
            "https://github.com/evil/r/issues/3",
            "https://example.com/o/r/issues/3",
            "https://github.com/o/r/pull/3",
            "not a url",
        ] {
            assert!(marked_url(listed, "o/r").is_err(), "{listed}");
        }
    }

    fn record(kind: RoleRecordKind) -> RoleReviewRecord {
        RoleReviewRecord {
            agent: "agt_r".into(),
            stage_run: "sr".into(),
            role: Some(VerificationRole::CodeReviewer),
            model: "m".into(),
            vendor: "v".into(),
            head: Some("1".repeat(40)),
            base: None,
            kind,
        }
    }

    /// A policy-refused pass's follow-up keeps its place and dedupes with the
    /// same finding from an eligible reviewer.
    #[test]
    fn a_refused_pass_follow_up_keeps_its_metadata_and_fingerprint() {
        let raised = RoleFinding {
            id: "REC-1".into(),
            role: VerificationRole::CodeReviewer,
            blocking: false,
            summary: "Add a doc comment".into(),
            location: Some("src/a.rs:12".into()),
            evidence: Some("missing".into()),
            category: Some("docs".into()),
        };
        let line = format!("{}: {}", raised.id, raised.display_line());
        let refused = RoleRecordKind::PolicyRefused {
            reason: "model outside policy".into(),
            scope_paths: Vec::new(),
            findings: vec![raised.clone()],
            resolved_findings: Vec::new(),
        };
        let eligible = RoleRecordKind::Verdict {
            outcome: RoleOutcome::AcceptedWithRecommendations,
            findings: vec![raised],
            resolved_findings: Vec::new(),
            unresolved_findings: Vec::new(),
            scope_paths: Vec::new(),
        };
        let found = |kind| {
            let ledger = ReviewBudgetLedger {
                records: vec![record(kind)],
                ..ReviewBudgetLedger::default()
            };
            role_finding(&line, &ledger, &|text: &str| text.to_owned()).expect("found")
        };
        let (refused, eligible) = (found(refused), found(eligible));
        assert_eq!(refused.category, "docs");
        assert_eq!(
            (refused.path.as_deref(), refused.line),
            (Some("src/a.rs"), Some(12))
        );
        assert!(
            refused.verdict.contains("refused by review policy"),
            "{refused:?}"
        );
        assert_eq!(fingerprint("o/r", &refused), fingerprint("o/r", &eligible));
    }

    #[test]
    fn a_location_parts_into_path_and_first_line() {
        let mut finding = RoleFinding {
            id: "REC-1".into(),
            role: VerificationRole::CodeReviewer,
            blocking: false,
            summary: "Add a doc comment".into(),
            location: None,
            evidence: None,
            category: None,
        };
        for location in [
            "./src/a.rs:12",
            "src/a.rs:12:5",
            "src/a.rs:12-14",
            "src/a.rs:12-14:3",
        ] {
            finding.location = Some(location.into());
            assert_eq!(finding.path_and_line(), (Some("src/a.rs"), Some(12)));
        }
        finding.location = Some("src/a.rs".into());
        assert_eq!(finding.path_and_line(), (Some("src/a.rs"), None));
        finding.location = Some(" ".into());
        assert_eq!(finding.path_and_line(), (None, None));
    }
}
