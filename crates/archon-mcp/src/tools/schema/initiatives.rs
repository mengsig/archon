//! Initiative tools: several items built against one shared contract.

use archon_core::initiative::InitiativeLimits;
use serde_json::json;

use super::{ToolDefinition, define, described_model_plan, model_reasons, object, onto, repo_ref};

pub(super) fn enqueue_initiative() -> ToolDefinition {
    let limits = InitiativeLimits::DEFAULT;
    let member = object(
        json!({
            "repo": repo_ref("Where this member's change is made."),
            "brief": {"type": "string", "minLength": 1, "description": "This member's task. Its agents also read the shared contract."},
            "request_excerpt": {"type": "string", "description": "Verbatim request text relevant to this member, including boundaries. Required for orchestrator enqueues without approved intent. Exclude unrelated conversation and other members' work."},
            "title": {"type": "string", "minLength": 1},
            "pipeline": {"type": "string", "minLength": 1},
            "model_plan": described_model_plan("As in enqueue: an effort above a stage's default needs model_reasons."),
            "model_reasons": model_reasons(),
            "autonomy": {"type": "object", "description": "As in enqueue; an atomic initiative's members merge by hand."},
            "after": {"type": "array", "items": {"type": "integer", "minimum": 0}, "description": "Positions (from 0) of earlier members this one waits for. Members build against the contract at once: wait only for one whose code this one cannot build or test without."},
            "onto": onto(),
            "intent": {"type": "object", "properties": {"id": {"type": "string"}, "version": {"type": "integer", "minimum": 1}, "requirements": {"type": "array", "items": {"type": "string"}}}, "required": ["id", "version"], "additionalProperties": false},
        }),
        &["repo", "brief"],
    );
    define(
        "enqueue_initiative",
        "Enqueue initiative",
        "Enqueue one change that spans repositories: an item per member, all built against one shared contract. Each member's agents read the contract and the other members' branches and pull requests. Returns the initiative id and its items.",
        object(
            json!({
                "title": {"type": "string", "minLength": 1, "description": "One line."},
                "contract": {"type": "string", "minLength": 1, "description": format!("What every member must agree on: names, formats, rollout order. At most {} bytes unless the operator raised it.", limits.contract_bytes)},
                "atomic": {"type": "boolean", "description": "Keep every pull request a draft until all members pass."},
                "members": {"type": "array", "minItems": 1, "items": member, "description": format!("At most {} unless the operator raised it.", limits.members)},
                "idempotency_key": {"type": "string", "minLength": 1},
            }),
            &["title", "contract", "members"],
        ),
        false,
    )
}

pub(super) fn update_initiative() -> ToolDefinition {
    define(
        "update_initiative",
        "Update initiative",
        "Add to an initiative's shared contract, or replace it. Give exactly one of `contract_append` and `contract`. Members still running are told the whole new contract; later ones read it from the start.",
        object(
            json!({
                "initiative": {"type": "string", "description": "Initiative id (`ini_…`) from enqueue_initiative."},
                "contract_append": {"type": "string", "minLength": 1, "description": "Text to add; the whole contract stays within its size limit."},
                "contract": {"type": "string", "minLength": 1, "description": "The whole new contract, for a revision that changes what was agreed."},
            }),
            &["initiative"],
        ),
        false,
    )
}
