//! Persistent fake GitHub over real Git repositories.

use super::*;
use serde_json::Value;

pub fn install_gh(h: &Harness) {
    std::fs::write(
        &h.ctx.config.github.binary,
        include_str!("initiative_gh.py"),
    )
    .unwrap();
    std::fs::set_permissions(
        &h.ctx.config.github.binary,
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
}

/// The same GitHub with no pull request until `gh pr create` opens one, as
/// archond's own delivery needs it (ARCHITECTURE §8.7).
pub fn install_explicit_gh(h: &Harness) {
    install_gh(h);
    let marker = h.ctx.config.github.binary.with_file_name("gh-explicit");
    std::fs::write(marker, "").unwrap();
}

/// Every `gh` call so far, as its arguments.
pub fn gh_calls(h: &Harness) -> Vec<Vec<String>> {
    let log = h.ctx.config.github.binary.with_file_name("gh-calls.jsonl");
    let raw = std::fs::read_to_string(log).unwrap_or_default();
    raw.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

pub fn prs(h: &Harness) -> Value {
    let raw = std::fs::read_to_string(h.dir.path().join("prs.json")).unwrap();
    serde_json::from_str(&raw).unwrap()
}

/// GitHub lists `branch`'s pull request, an open draft with its owner's
/// body, as #`number`, whatever it listed for the branch before.
pub fn list_as(h: &Harness, branch: &str, number: u64) {
    assert!(!branch.is_empty() && number > 0, "a branch's pull request");
    let file = h.dir.path().join("prs.json");
    let mut state: Value = match std::fs::read_to_string(&file) {
        Ok(raw) => serde_json::from_str(&raw)
            .unwrap_or_else(|error| panic!("parsing {}: {error}", file.display())),
        // No `gh` call has written it yet.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => panic!("reading {}: {error}", file.display()),
    };
    let shown = file.display();
    assert!(
        state.is_object(),
        "{shown} holds no pull requests by branch: {state}"
    );
    state[branch] = serde_json::json!({
        "url": format!("https://github.com/o/r/pull/{number}"),
        "number": number,
        "headRefName": branch,
        "baseRefName": "main",
        "state": "OPEN",
        "body": "Change details.",
        "title": "",
        "isDraft": true,
        "autoMerge": false,
        "createdAt": "2026-10-15T09:01:00Z",
    });
    std::fs::write(file, serde_json::to_string(&state).unwrap()).unwrap();
}

pub fn set_pr(h: &Harness, branch: &str, field: &str, value: Value) {
    let mut state = prs(h);
    state[branch][field] = value;
    std::fs::write(
        h.dir.path().join("prs.json"),
        serde_json::to_string(&state).unwrap(),
    )
    .unwrap();
}

pub fn commit(tree: &Path, file: &str, content: &str) -> String {
    std::fs::write(tree.join(file), content).unwrap();
    git(tree, &["add", file]);
    git(tree, &["commit", "-m", "Change fixture"]);
    git(tree, &["rev-parse", "HEAD"])
}

pub async fn finish_item(h: &Harness, item: &QueueItemId) {
    for _ in 0..5 {
        let stages = h.running().await;
        let run = h.run(item).await;
        for stage in stages.iter().filter(|s| s.run == run.id) {
            let outcome = if stage.stage_id == "review" {
                verdict(true)
            } else {
                completed("passed")
            };
            archon_daemon::executor::stage_settled(
                &h.ctx,
                stage.aether_agent.as_ref().unwrap(),
                outcome,
            )
            .await
            .unwrap();
        }
        h.dispatch().await;
        if matches!(h.state(item).await, QueueState::Succeeded { .. }) {
            return;
        }
    }
    panic!("item did not succeed: {:?}", h.state(item).await);
}
