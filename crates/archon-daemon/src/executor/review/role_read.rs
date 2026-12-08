//! Read a role reviewer's result as the item review ledger records it, its range
//! resolved in the run's repository.

use std::path::{Path, PathBuf};

use archon_core::config::ReviewStrategy;
use archon_core::error::ArchonError;
use archon_core::ports::{RoleRead, RoleResultReader, RoleUnread};
use archon_core::run::StageRun;
use archon_pipeline::review::roles::{RoleVerdict, VerificationRole};
use async_trait::async_trait;
use serde_json::Value;

use crate::context::DaemonContext;
use crate::worktree;

/// A readable role verdict with its head and base resolved to full commit ids.
pub(super) struct Resolved {
    pub(super) verdict: RoleVerdict,
    pub(super) head: String,
    pub(super) base: Option<String>,
}

/// Why a result is unreadable, with the role it names when it names one.
pub(super) type Unreadable = (Option<VerificationRole>, String);

/// Parse a role result and resolve its range in `workspace`: the head must exist and
/// a stated base must be a distinct ancestor of it.
pub(super) async fn resolve(
    workspace: &Path,
    agent: &str,
    summary: &str,
    structured: Option<&Value>,
) -> Result<Result<Resolved, Unreadable>, ArchonError> {
    let verdict = match RoleVerdict::parse(agent, summary, structured) {
        Ok(verdict) => verdict,
        Err(why) => return Ok(Err((VerificationRole::of_result(structured).ok(), why))),
    };
    let role = Some(verdict.role);
    if let Some(why) = verdict.coverage_error.clone() {
        return Ok(Err((role, why)));
    }
    let Some(head) = commit(workspace, &verdict.head).await? else {
        let why = format!("reviewed commit {} does not resolve", verdict.head);
        return Ok(Err((role, why)));
    };
    let base = match resolve_base(workspace, verdict.base.as_deref(), &head).await? {
        Ok(base) => base,
        Err(why) => return Ok(Err((role, why))),
    };
    assert!(
        matches!(head.len(), 40 | 64),
        "a resolved head is a full commit id"
    );
    assert!(base.as_ref() != Some(&head), "a base precedes its head");
    Ok(Ok(Resolved {
        verdict,
        head,
        base,
    }))
}

async fn commit(workspace: &Path, raw: &str) -> Result<Option<String>, ArchonError> {
    let ws = workspace.to_path_buf();
    let sha = raw.to_owned();
    tokio::task::spawn_blocking(move || worktree::commit_id(&ws, &sha))
        .await
        .map_err(|e| ArchonError::io("resolve role review commit", std::io::Error::other(e)))?
}

async fn is_ancestor(workspace: &Path, ancestor: &str, of: &str) -> Result<bool, ArchonError> {
    let (ws, ancestor, of) = (workspace.to_path_buf(), ancestor.to_owned(), of.to_owned());
    tokio::task::spawn_blocking(move || worktree::is_ancestor(&ws, &ancestor, &of))
        .await
        .map_err(|e| ArchonError::io("check role review ancestry", std::io::Error::other(e)))?
}

async fn resolve_base(
    workspace: &Path,
    raw: Option<&str>,
    head: &str,
) -> Result<Result<Option<String>, String>, ArchonError> {
    let Some(raw) = raw else {
        return Ok(Ok(None));
    };
    let base = commit(workspace, raw).await?;
    if let Some(base) = base
        && base != head
        && is_ancestor(workspace, &base, head).await?
    {
        return Ok(Ok(Some(base)));
    }
    Ok(Err(format!(
        "review base {raw} is not an ancestor of {head}"
    )))
}

/// Reads role results in one run's workspace by the ledger's rules, for the
/// reviewer history walk.
#[derive(Debug)]
pub struct WorkspaceRoles(PathBuf);

impl WorkspaceRoles {
    pub fn new(workspace: PathBuf) -> Self {
        assert!(
            workspace.is_absolute(),
            "a run workspace is an absolute path"
        );
        Self(workspace)
    }

    /// The reader for `stage`'s reviewers; `None` when the stage does not review by role.
    pub(super) async fn of(
        ctx: &DaemonContext,
        stage: &StageRun,
    ) -> Result<Option<Self>, ArchonError> {
        let store = ctx.store.lock().await;
        if super::budget::stage_strategy(&store, stage)? != ReviewStrategy::Roles {
            return Ok(None);
        }
        Ok(Some(Self::new(store.run(&stage.run)?.workspace)))
    }
}

#[async_trait]
impl RoleResultReader for WorkspaceRoles {
    async fn read(
        &self,
        summary: &str,
        structured: Option<&Value>,
    ) -> Result<Result<RoleRead, RoleUnread>, ArchonError> {
        let read = resolve(&self.0, "role-result", summary, structured).await?;
        Ok(read
            .map(|found| RoleRead {
                role: found.verdict.role.as_str().to_owned(),
                head: found.head,
                base: found.base,
            })
            .map_err(|(role, why)| RoleUnread {
                role: role.map(|role| role.as_str().to_owned()),
                why,
            }))
    }
}
