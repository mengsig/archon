//! Fetch-and-format helpers shared by the CLI commands and the chat's
//! slash commands, so `/status` and `archon status` read the same.

use archon_client::ArchonClient;
use archon_core::config::{AetherMode, Config};
use archon_core::id::{QueueItemId, queue_item_prefix};
use archon_core::lesson::{Lesson, LessonQuery, LessonState};
use archon_core::protocol::{
    AetherLinkStatus, DaemonStatus, ItemQuery, ItemSummary, Reply, Request,
};
use archon_core::queue::QueueState;
use archon_core::repo::Repo;

use crate::connect::unexpected;
use crate::format;

/// Lower-case and check state filters, so a typo is an error rather than
/// an empty listing.
pub fn parse_states(states: &[String]) -> anyhow::Result<Vec<String>> {
    let parsed: Vec<String> = states
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    if let Some(bad) = parsed
        .iter()
        .find(|s| !QueueState::KINDS.contains(&s.as_str()))
    {
        return Err(archon_core::ArchonError::Invalid(format!(
            "unknown queue state {bad:?}; use one of {}",
            QueueState::KINDS.join(", ")
        ))
        .into());
    }
    assert_eq!(parsed.len(), states.len(), "every filter is kept");
    Ok(parsed)
}

/// The item `text` names: a whole id, or the start of one, either with or
/// without `qi_` and in any case. archond resolves a start in one request.
pub async fn resolve_item(client: &ArchonClient, text: &str) -> anyhow::Result<QueueItemId> {
    resolve_item_call(client, text).await?
}

/// Keep the client failure separate from the result of resolving the argument.
pub async fn resolve_item_call(
    client: &ArchonClient,
    text: &str,
) -> Result<anyhow::Result<QueueItemId>, archon_core::ArchonError> {
    let prefix = match queue_item_prefix(text) {
        Ok(prefix) => prefix,
        Err(error) => return Ok(Err(error.into())),
    };
    if let Ok(id) = QueueItemId::parse(&prefix) {
        assert_eq!(id.as_str(), prefix, "a whole id is kept as stored");
        return Ok(Ok(id));
    }
    let item = match client
        .call(Request::ResolveItem {
            prefix: prefix.clone(),
        })
        .await?
    {
        Ok(Reply::Item(item)) => item,
        Ok(other) => return Ok(Err(unexpected(&other, "item"))),
        Err(error) => return Ok(Err(archon_client::refusal_error(error).into())),
    };
    assert!(
        item.id.as_str().starts_with(&prefix),
        "archond resolved {prefix} to {}",
        item.id
    );
    Ok(Ok(item.id))
}

pub async fn fetch_status(client: &ArchonClient) -> anyhow::Result<DaemonStatus> {
    match client.request(Request::Status(Default::default())).await? {
        Reply::Status(status) => Ok(*status),
        other => Err(unexpected(&other, "status")),
    }
}

pub async fn fetch_repos(client: &ArchonClient) -> anyhow::Result<Vec<Repo>> {
    match client.request(Request::RepoList).await? {
        Reply::Repos(repos) => Ok(repos),
        other => Err(unexpected(&other, "repos")),
    }
}

pub async fn fetch_summaries(
    client: &ArchonClient,
    query: ItemQuery,
) -> anyhow::Result<Vec<ItemSummary>> {
    match client.request(Request::ListItemSummaries(query)).await? {
        Reply::ItemSummaries(rows) => Ok(rows),
        other => Err(unexpected(&other, "item_summaries")),
    }
}

pub async fn status_text(client: &ArchonClient, verbose: bool) -> anyhow::Result<String> {
    let mut status = fetch_status(client).await?;
    // Older daemons have no waiting_items field; preserve their approval view.
    if status.waiting_items.is_empty() && (status.open_questions > 0 || status.open_gates > 0) {
        status.waiting_items = fetch_summaries(
            client,
            ItemQuery {
                states: vec!["running".into()],
                limit: Some(usize::MAX),
                ..ItemQuery::default()
            },
        )
        .await?
        .into_iter()
        .filter(|row| row.waiting_on.is_some())
        .collect();
    }
    let names = format::repo_names(&fetch_repos(client).await?);
    let (installed, dedicated) = aether_status_context(&status).await;
    let mut text =
        format::status_with_aether(&status, &names, verbose, installed.as_ref(), dedicated);
    let lessons = proposed_lessons(client).await?;
    if !lessons.is_empty() {
        text.push_str("\n\nProposed lessons waiting for you:\n");
        text.push_str(&crate::cmd::lessons::proposed_text(&lessons));
    }
    Ok(text)
}

async fn aether_status_context(
    status: &DaemonStatus,
) -> (Option<crate::cmd::update::version::Version>, Option<bool>) {
    if !matches!(status.aether, AetherLinkStatus::Connected { .. }) {
        return (None, None);
    }
    let dedicated = match Config::load_default() {
        Ok(config) => config.aether.mode == AetherMode::Dedicated,
        Err(error) => {
            tracing::warn!(%error, "reading Aether mode for status");
            return (None, None);
        }
    };
    let installed = if dedicated {
        match crate::cmd::update::aether::installed_version().await {
            Ok(installed) => installed,
            Err(error) => {
                tracing::warn!(%error, "reading the installed Aether version for status");
                None
            }
        }
    } else {
        None
    };
    (installed, Some(dedicated))
}

pub async fn queue_text(client: &ArchonClient, query: ItemQuery) -> anyhow::Result<String> {
    let rows = fetch_summaries(client, query).await?;
    let names = format::repo_names(&fetch_repos(client).await?);
    Ok(format::items(&rows, &names, archon_core::now()))
}

async fn proposed_lessons(client: &ArchonClient) -> anyhow::Result<Vec<Lesson>> {
    let query = LessonQuery {
        state: Some(LessonState::Proposed),
        ..LessonQuery::default()
    };
    match client.request(Request::Lessons(query)).await? {
        Reply::Lessons(lessons) => Ok(lessons),
        other => Err(unexpected(&other, "lessons")),
    }
}

/// The proposed lessons, and how to accept or retract one.
pub async fn proposed_lessons_text(client: &ArchonClient) -> anyhow::Result<String> {
    Ok(crate::cmd::lessons::proposed_text(
        &proposed_lessons(client).await?,
    ))
}

/// `full` shows every stage's whole summary instead of its first lines.
pub async fn item_text(
    client: &ArchonClient,
    item: QueueItemId,
    full: bool,
) -> anyhow::Result<String> {
    let detail = match client
        .request(Request::GetItem { item: item.clone() })
        .await?
    {
        Reply::ItemDetail(detail) => detail,
        other => return Err(unexpected(&other, "item_detail")),
    };
    assert_eq!(detail.item.id, item, "archond described the item asked for");
    let names = format::repo_names(&fetch_repos(client).await?);
    Ok(format::item_detail(&detail, &names, full))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_are_checked_and_normalised() {
        let parsed = parse_states(&["Running".to_owned(), " failed".to_owned()]).unwrap();
        assert_eq!(parsed, ["running", "failed"]);
        let error = parse_states(&["runing".to_owned()]).unwrap_err();
        assert!(error.to_string().contains("\"runing\""));
        assert!(parse_states(&[]).unwrap().is_empty());
    }
}
