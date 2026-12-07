use std::path::Path;

use archon_core::error::ArchonError;
use archon_core::repo::Repo;
use archon_core::run::{LineKind, PipelineRun, markdown_lines};
use archon_pipeline::{review::CapFindings, ship::MAX_BODY_CHARS};

use super::super::gh::{self, PullRequest};
use crate::context::DaemonContext;

pub(super) fn has_blockers(cap: &CapFindings) -> bool {
    !cap.blockers.is_empty()
}

pub(super) fn needs_draft(cap: &CapFindings) -> bool {
    has_blockers(cap) || !cap.follow_ups.is_empty()
}

fn owner(run: &PipelineRun) -> String {
    format!("<!-- archon:review-cap-draft:{} -->", run.id)
}

pub(super) fn owned_body(run: &PipelineRun, body: &str) -> String {
    fit(&owner(run), body)
}

fn owner_key(run: &PipelineRun, pr: &PullRequest) -> String {
    format!("review-cap-draft:{}:{}", run.id, pr.url)
}

// Creation can lose its reply. Capture Archon's first line before any body layout rewrites it.
pub(super) async fn remember_draft(
    ctx: &DaemonContext,
    run: &PipelineRun,
    pr: &PullRequest,
) -> Result<(), ArchonError> {
    assert!(pr.is_open());
    if pr.is_draft && pr.body.lines().next() == Some(owner(run).as_str()) {
        ctx.store.lock().await.kv_set(&owner_key(run, pr), "1")?;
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
        return remember_draft(ctx, run, pr).await;
    }
    let github = GitHub {
        binary: &ctx.config.github.binary,
        repo,
    };
    let marked = owner(run);
    let body = without(&pr.body, &marked, &marked);
    github.edit(pr, &fit(&marked, &body)).await?;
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
        .kv_set(&owner_key(run, &observed), "1")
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
    let marker = format!("<!-- archon:review-cap-note:{} -->", run.id);
    let end = format!("<!-- /archon:review-cap-note:{} -->", run.id);
    let mut body = without(&pr.body, &marker, &end);
    let note = if has_blockers(cap) {
        let list = render(cap.blockers.iter().chain(&cap.follow_ups));
        let key = format!("{}-blockers-{}", run.id, u8::from(cap.fix_round));
        let snippet: String = list.chars().take(3_000).collect();
        let full = if snippet.len() == list.len() {
            String::new()
        } else {
            let url = github.comments(&pr, pr.number, &key, &list).await?;
            format!("\n\n[Full finding list and continuation]({url})")
        };
        format!("## Review blockers\n\n{snippet}{full}")
    } else if !cap.follow_ups.is_empty() {
        let issue = github
            .issue(run, &pr, &render(cap.follow_ups.iter()))
            .await?;
        format!("Review follow-ups are tracked in {issue}.")
    } else {
        String::new()
    };
    if !note.is_empty() {
        body = fit(&format!("{marker}\n{note}\n{end}"), &body);
    }
    github.edit(&pr, &body).await?;
    let key = owner_key(run, &pr);
    let owned = ctx.store.lock().await.kv_get(&key)?.as_deref() == Some("1");
    if pr.is_draft && owned && !keep_draft && !has_blockers(cap) {
        gh::text(github.binary, repo, &["pr", "ready", &pr.url]).await?;
        pr.is_draft = false;
    }
    if owned && !pr.is_draft {
        body = without(&body, &owner(run), &owner(run));
        github.edit(&pr, &body).await?;
        ctx.store.lock().await.kv_delete(&key)?;
    }
    pr.body = body;
    Ok(pr)
}

struct GitHub<'a> {
    binary: &'a Path,
    repo: &'a Repo,
}

impl GitHub<'_> {
    async fn edit(&self, pr: &PullRequest, body: &str) -> Result<(), ArchonError> {
        assert!(pr.is_open());
        let args = ["pr", "edit", &pr.url, "--body-file", "-"];
        if pr.body != body {
            let body = bounded_body(body, MAX_BODY_CHARS);
            gh::succeeded(
                gh::run(self.binary, self.repo, &args, Some(&body)).await?,
                "gh pr edit",
            )?;
        }
        Ok(())
    }

    async fn issue(
        &self,
        run: &PipelineRun,
        pr: &PullRequest,
        text: &str,
    ) -> Result<String, ArchonError> {
        let endpoint = format!("repos/{}/issues", pr.identity().repository);
        let marker = format!("<!-- archon:review-cap:{}-issue -->", run.id);
        let since = run
            .started_at
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let query = format!("{endpoint}?state=all&per_page=100&since={since}");
        let preview: String = text.chars().take(50_000).collect();
        let overflow = if preview.len() < text.len() {
            "\n\nThe full list follows in comments."
        } else {
            ""
        };
        let title = format!("Review follow-ups for #{}", pr.number);
        let body = format!(
            "{marker}\n\nFollow-ups from {}.\n\n{preview}{overflow}",
            pr.url
        );
        let url = self
            .ensure(
                &pr.identity().host,
                &query,
                &endpoint,
                &marker,
                serde_json::json!({"title": title, "body": body}),
            )
            .await?;
        if !overflow.is_empty() {
            let number = url
                .rsplit('/')
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| {
                    ArchonError::Protocol(format!("invalid review issue URL {url:?}"))
                })?;
            self.comments(pr, number, &format!("{}-follow-ups", run.id), text)
                .await?;
        }
        Ok(url)
    }

    async fn comments(
        &self,
        pr: &PullRequest,
        number: u64,
        key: &str,
        mut text: &str,
    ) -> Result<String, ArchonError> {
        assert!(!text.is_empty() && number > 0);
        let endpoint = format!(
            "repos/{}/issues/{number}/comments",
            pr.identity().repository
        );
        let query = format!("{endpoint}?per_page=100");
        let mut first = None;
        for page in 1.. {
            let end = text
                .char_indices()
                .nth(15_000)
                .map_or(text.len(), |(pos, _)| pos);
            let (part, rest) = text.split_at(end);
            let marker = format!("<!-- archon:review-cap:{key}-{page} -->");
            let body = format!("{marker}\n\n{part}");
            let url = self
                .ensure(
                    &pr.identity().host,
                    &query,
                    &endpoint,
                    &marker,
                    serde_json::json!({"body": body}),
                )
                .await?;
            first.get_or_insert(url);
            if rest.is_empty() {
                return Ok(first.expect("at least one comment"));
            }
            text = rest;
        }
        unreachable!()
    }

    async fn ensure(
        &self,
        host: &str,
        query: &str,
        endpoint: &str,
        marker: &str,
        payload: serde_json::Value,
    ) -> Result<String, ArchonError> {
        assert!(endpoint.starts_with("repos/"));
        assert!(marker.starts_with("<!-- archon:review-cap:"));
        let filter = format!(
            ".[] | select(.pull_request == null and ((.body // \"\") | split(\"\\n\")[0]) == {marker:?}) | .html_url"
        );
        let api = ["api", "--hostname", host];
        let list = [api.as_slice(), &["--paginate", query, "--jq", &filter]].concat();
        let listed = gh::text(self.binary, self.repo, &list).await?;
        if let Some(url) = listed.lines().next().filter(|url| !url.is_empty()) {
            return Ok(url.to_owned());
        }
        let args = [
            api.as_slice(),
            &[
                "--method",
                "POST",
                endpoint,
                "--input",
                "-",
                "--jq",
                ".html_url",
            ],
        ]
        .concat();
        let created = gh::run(self.binary, self.repo, &args, Some(&payload.to_string())).await?;
        let url = gh::succeeded(created, "gh api publish review findings")?;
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

fn prose_line(body: &str, marker: &str) -> Option<usize> {
    markdown_lines(body).find_map(|(kind, line)| {
        (kind == LineKind::Prose && line == marker)
            .then(|| line.as_ptr() as usize - body.as_ptr() as usize)
    })
}

fn without(body: &str, marker: &str, end: &str) -> String {
    match (prose_line(body, marker), prose_line(body, end)) {
        (Some(start), Some(stop)) if start <= stop => {
            format!(
                "{}{}",
                &body[..start],
                body[stop + end.len()..].trim_start_matches(['\r', '\n'])
            )
        }
        _ => body.to_owned(),
    }
}
