use std::path::Path;

use futures_util::FutureExt as _;

use archon_core::error::ArchonError;
use archon_core::protocol::{GithubKind, GithubRef};
use archon_core::repo::{GH_HOST, Repo};
use archon_core::run::{LineKind, PipelineRun, markdown_lines};
use archon_pipeline::{review::CapFindings, ship::MAX_BODY_CHARS};
use archon_queue::store::OutboxPurpose;

use super::super::gh::{self, PullRequest};
use super::evidence;
use crate::context::DaemonContext;

const CONVERTED_DRAFT: &str = "1";

pub(super) fn has_blockers(cap: &CapFindings) -> bool {
    !cap.blockers.is_empty()
}

pub(super) fn needs_draft(cap: &CapFindings) -> bool {
    has_blockers(cap) || !cap.follow_ups.is_empty()
}

fn creation_key(run: &PipelineRun) -> String {
    format!("review-cap-create:{}", run.id)
}

pub(super) async fn owned_body(
    ctx: &DaemonContext,
    run: &PipelineRun,
    body: &str,
) -> Result<String, ArchonError> {
    let key = creation_key(run);
    let mut store = ctx.store.lock().await;
    let marker = match store.kv_get(&key)? {
        Some(marker) => marker,
        None => {
            let marker = format!(
                "<!-- archon:review-cap-draft:{} -->",
                ulid::Ulid::generate()
            );
            store.kv_set(&key, &marker)?;
            marker
        }
    };
    Ok(fit(&marker, body))
}

fn owner_key(run: &PipelineRun, pr: &PullRequest) -> String {
    format!("review-cap-draft:{}:{}", run.id, pr.url)
}

// Match the persisted creation token before any body edit, even after a lost reply.
pub(super) async fn remember_draft(
    ctx: &DaemonContext,
    run: &PipelineRun,
    pr: &PullRequest,
) -> Result<(), ArchonError> {
    assert!(pr.is_open());
    assert_eq!(pr.head_ref_name, run.branch);
    let key = creation_key(run);
    let mut store = ctx.store.lock().await;
    if let Some(marker) = store.kv_get(&key)? {
        if pr.is_draft && pr.body.lines().next() == Some(marker.as_str()) {
            store.kv_set(&owner_key(run, pr), &marker)?;
        }
        store.kv_delete(&key)?;
    }
    Ok(())
}

pub(super) async fn draft_branch(
    ctx: &DaemonContext,
    repo: &Repo,
    run: &PipelineRun,
) -> Result<(), ArchonError> {
    let prs = gh::of_branch(&ctx.config.github.binary, repo, &run.branch, true).await?;
    match prs.as_slice() {
        [] => Ok(()),
        [pr] => draft(ctx, repo, run, pr).await,
        _ => Err(ArchonError::Invalid(format!(
            "multiple open pull requests for {}",
            run.branch
        ))),
    }
}

pub(super) async fn draft(
    ctx: &DaemonContext,
    repo: &Repo,
    run: &PipelineRun,
    pr: &PullRequest,
) -> Result<(), ArchonError> {
    if !pr.is_open() {
        return Err(ArchonError::Invalid(format!(
            "{} is no longer open",
            pr.url
        )));
    }
    if pr.is_draft {
        return Ok(());
    }
    let github = GitHub {
        binary: &ctx.config.github.binary,
        repo,
    };
    gh::text(github.binary, repo, &["pr", "ready", &pr.url, "--undo"]).await?;
    let observed = gh::view_headed(github.binary, repo, &pr.url).await?.pr;
    if !observed.is_open() || !observed.is_draft {
        return Err(ArchonError::Unavailable(format!(
            "GitHub has not made {} a draft",
            pr.url
        )));
    }
    ctx.store
        .lock()
        .await
        .kv_set(&owner_key(run, &observed), CONVERTED_DRAFT)
}

pub(super) async fn publish(
    ctx: &DaemonContext,
    repo: &Repo,
    run: &PipelineRun,
    pr: &PullRequest,
    cap: &CapFindings,
    keep_draft: bool,
) -> Result<PullRequest, ArchonError> {
    let github = GitHub {
        binary: &ctx.config.github.binary,
        repo,
    };
    let mut pr = gh::view_headed(github.binary, repo, &pr.url).await?.pr;
    if !pr.is_open() || has_blockers(cap) && !pr.is_draft {
        return Err(ArchonError::Unavailable(format!(
            "{} must be open and draft while blockers remain",
            pr.url
        )));
    }
    let mut body = github.review_body(ctx, run, &pr, cap).boxed().await?;
    github.edit(&pr, &body).await?;
    let key = owner_key(run, &pr);
    let owner = ctx.store.lock().await.kv_get(&key)?;
    if pr.is_draft && owner.is_some() && !keep_draft && !has_blockers(cap) {
        gh::text(github.binary, repo, &["pr", "ready", &pr.url]).await?;
        pr.is_draft = false;
    }
    if let Some(marker) = owner.filter(|_| !pr.is_draft) {
        if marker != CONVERTED_DRAFT {
            body = without(&body, &marker, &marker);
            github.edit(&pr, &body).await?;
        }
        ctx.store.lock().await.kv_delete(&key)?;
    }
    pr.body = body;
    Ok(pr)
}

async fn post_run_note(
    ctx: &DaemonContext,
    run: &PipelineRun,
    target: GithubRef,
    purpose: OutboxPurpose,
    note: &str,
) -> Result<(), ArchonError> {
    use crate::github::outbox;
    use archon_core::id::OutboxToken;
    use archon_queue::store::OutboxIntent;

    assert_eq!(target.host, GH_HOST);
    assert!(target.number > 0);
    let token = OutboxToken::new();
    let body = crate::github::reply_body(note, &token)?;
    let intent = OutboxIntent {
        token,
        purpose,
        item: Some(run.item.clone()),
        run: Some(run.id.clone()),
        body,
        target,
    };
    let deadline = tokio::time::Instant::now() + archon_core::github::REPLY_BUDGET;
    outbox::send(&ctx.store, &ctx.config.github.binary, intent, deadline).await?;
    Ok(())
}

struct GitHub<'a> {
    binary: &'a Path,
    repo: &'a Repo,
}

async fn preview_findings(
    ctx: &DaemonContext,
    repo: &Repo,
    run: &PipelineRun,
    pr: &PullRequest,
    text: String,
    limit: usize,
) -> Result<String, ArchonError> {
    assert!(limit > 0 && limit < MAX_BODY_CHARS);
    assert!(pr.is_open());
    let mut preview: String = text.chars().take(limit).collect();
    if preview.len() < text.len() {
        let pointer = evidence::host_findings(ctx, repo, run, &pr.identity(), text).await?;
        preview.push_str("\n\n");
        preview.push_str(&pointer);
    }
    Ok(preview)
}

impl GitHub<'_> {
    async fn review_body(
        &self,
        ctx: &DaemonContext,
        run: &PipelineRun,
        pr: &PullRequest,
        cap: &CapFindings,
    ) -> Result<String, ArchonError> {
        let marker = format!("<!-- archon:review-cap-note:{} -->", run.id);
        let end = format!("<!-- /archon:review-cap-note:{} -->", run.id);
        let body = without(&pr.body, &marker, &end);
        let section = |note: &str| format!("{marker}\n{note}\n{end}\n\n{body}");
        let findings = render(cap.blockers.iter().chain(&cap.follow_ups));
        if findings.is_empty() {
            return Ok(body);
        }
        let issue_text = if has_blockers(cap) {
            let preview = preview_findings(ctx, self.repo, run, pr, findings, 3_000).await?;
            let note = format!("## Review blockers\n\n{preview}");
            let proposed = section(&note);
            if proposed.chars().count() <= MAX_BODY_CHARS {
                return Ok(proposed);
            }
            note
        } else {
            findings
        };
        let issue = self.issue(ctx, run, pr, issue_text, cap.fix_round).await?;
        let note = if has_blockers(cap) {
            format!("Review blockers are tracked in {issue}.")
        } else {
            format!("Review follow-ups are tracked in {issue}.")
        };
        let proposed = section(&note);
        if proposed.chars().count() <= MAX_BODY_CHARS {
            return Ok(proposed);
        }
        let pr = pr.identity();
        if pr.host == GH_HOST {
            let target = GithubRef {
                host: pr.host,
                repo: pr.repository,
                number: pr.number,
                kind: GithubKind::PullRequest,
            };
            post_run_note(ctx, run, target, OutboxPurpose::Ship, &note).await?;
        }
        Ok(body)
    }

    async fn edit(&self, pr: &PullRequest, body: &str) -> Result<(), ArchonError> {
        assert!(pr.is_open());
        let args = ["pr", "edit", &pr.url, "--body-file", "-"];
        if pr.body != body {
            gh::succeeded(
                gh::run(self.binary, self.repo, &args, Some(body)).await?,
                "gh pr edit",
            )?;
        }
        Ok(())
    }

    async fn issue(
        &self,
        ctx: &DaemonContext,
        run: &PipelineRun,
        pr: &PullRequest,
        text: String,
        fix_round: bool,
    ) -> Result<String, ArchonError> {
        let target = pr.identity();
        let endpoint = format!("repos/{}/issues", target.repository);
        let marker = format!("<!-- archon:review-cap:{}-issue -->", run.id);
        let since = run
            .started_at
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let query = format!("{endpoint}?state=all&per_page=100&since={since}");
        let preview = preview_findings(ctx, self.repo, run, pr, text, 50_000).await?;
        if let Some(url) = self.find_issue(&target.host, &query, &marker).await? {
            if !fix_round {
                return Ok(url);
            }
            if target.host == GH_HOST {
                let prefix = format!("https://{}/{}/issues/", target.host, target.repository);
                let number = url
                    .strip_prefix(&prefix)
                    .and_then(|n| n.parse::<u64>().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| {
                        ArchonError::Protocol(format!("invalid review issue URL: {url}"))
                    })?;
                let issue = GithubRef {
                    host: target.host,
                    repo: target.repository,
                    number,
                    kind: GithubKind::Issue,
                };
                let update = format!("Findings after the draft fix for {}.\n\n{preview}", pr.url);
                post_run_note(ctx, run, issue, OutboxPurpose::Reply, &update).await?;
                return Ok(url);
            }
        }
        let marker = if fix_round {
            let marker = format!("<!-- archon:review-cap:{}-fix-issue -->", run.id);
            if let Some(url) = self.find_issue(&target.host, &query, &marker).await? {
                return Ok(url);
            }
            marker
        } else {
            marker
        };
        let title = format!("Review follow-ups for #{}", pr.number);
        let body = format!("{marker}\n\nFollow-ups from {}.\n\n{preview}", pr.url);
        self.open_issue(
            &target.host,
            &endpoint,
            serde_json::json!({"title": title, "body": body}),
        )
        .await
    }

    async fn find_issue(
        &self,
        host: &str,
        query: &str,
        marker: &str,
    ) -> Result<Option<String>, ArchonError> {
        assert!(query.starts_with("repos/"));
        assert!(marker.starts_with("<!-- archon:review-cap:"));
        let filter = format!(
            ".[] | select(.pull_request == null and ((.body // \"\") | split(\"\\n\")[0]) == {marker:?}) | .html_url"
        );
        let list = [
            "api",
            "--hostname",
            host,
            "--paginate",
            query,
            "--jq",
            &filter,
        ];
        let listed = gh::text(self.binary, self.repo, &list).await?;
        Ok(listed
            .lines()
            .find(|url| !url.is_empty())
            .map(str::to_owned))
    }

    async fn open_issue(
        &self,
        host: &str,
        endpoint: &str,
        payload: serde_json::Value,
    ) -> Result<String, ArchonError> {
        let args = [
            "api",
            "--hostname",
            host,
            "--method",
            "POST",
            endpoint,
            "--input",
            "-",
            "--jq",
            ".html_url",
        ];
        let published = gh::run(self.binary, self.repo, &args, Some(&payload.to_string())).await?;
        let url = gh::succeeded(published, "gh api publish review findings")?;
        if !url.trim().starts_with("https://") {
            return Err(ArchonError::Protocol(
                "GitHub returned no review publication URL".into(),
            ));
        }
        Ok(url.trim().to_owned())
    }
}

fn render<'a>(findings: impl Iterator<Item = &'a String>) -> String {
    findings
        .flat_map(|finding| finding.lines())
        .map(|line| format!("    {line}\n"))
        .collect()
}

fn fit(prefix: &str, body: &str) -> String {
    assert!(!prefix.is_empty());
    assert!(prefix.chars().count() + 2 < MAX_BODY_CHARS);
    let budget = MAX_BODY_CHARS - prefix.chars().count() - 2;
    format!("{prefix}\n\n{}", bounded_body(body.trim(), budget))
}

fn bounded_body(body: &str, budget: usize) -> String {
    assert!(budget > 0);
    if body.chars().count() > budget {
        format!("{}…", body.chars().take(budget - 1).collect::<String>())
    } else {
        body.to_owned()
    }
}

fn without(body: &str, marker: &str, end: &str) -> String {
    let mut start = None;
    for (_, line) in markdown_lines(body).filter(|(kind, _)| *kind == LineKind::Prose) {
        let offset = line.as_ptr() as usize - body.as_ptr() as usize;
        if line == marker {
            start = Some(offset);
        }
        if line == end
            && let Some(start) = start
        {
            let tail = &body[offset + end.len()..];
            let tail = tail
                .strip_prefix("\r\n\r\n")
                .or_else(|| tail.strip_prefix("\n\n"))
                .unwrap_or(tail);
            return format!("{}{tail}", &body[..start]);
        }
    }
    body.to_owned()
}
