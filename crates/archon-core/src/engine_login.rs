//! An engine whose login failed or expired, as its agent's failure words it.
//! Archon holds such an engine instead of failing its stages (ARCHITECTURE §7.3).

use crate::run::StageOutcome;

/// What an agent failure says when its engine's login failed. Aether words a
/// model error `<Class>: <message>`, as in `Auth: token expired`.
const LOGIN_WORDS: [&str; 10] = [
    "auth:",
    "provider_auth",
    "could not be refreshed",
    "/login",
    "authenticat",
    "unauthorized",
    "not logged in",
    "login expired",
    "oauth",
    "credential",
];

/// Whether an agent failure's `error` says its engine's login failed.
pub fn is_login_failure(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    LOGIN_WORDS.iter().any(|word| error.contains(word))
}

/// The failure kind Aether gives an engine's refused login, in a failed
/// task's `structured` field or an agent's suspension.
pub const PROVIDER_AUTH: &str = "provider_auth";

/// What an older Aether, which names no kind, says of Claude Code's refused login.
const AUTH_FALLBACK_TEXT: &str = "Failed to authenticate";

/// What Aether reported that may name an engine's refused login.
#[derive(Debug, Clone, Copy)]
pub enum AuthSignal<'a> {
    /// A failed task (or a failed agent's status) with its `error` text and
    /// `structured` detail.
    Failure {
        error: &'a str,
        structured: Option<&'a serde_json::Value>,
    },
    /// The one-line `reason` of an `agent.blocked` event, as
    /// `exhausted: claude-code credentials; next probe 10:05`.
    BlockedEvent(&'a str),
    /// A blocked agent's `status.reason` object.
    BlockReason(&'a serde_json::Value),
}

/// Whether `signal` reports its engine's refused login. Every name Archon
/// matches lives here: the `provider_auth` kind (as `kind` or `class`, at the
/// top or under `error`, `failure` or `reason`), an older Aether's
/// "Failed to authenticate", and a suspension `exhausted` on `credentials`.
/// A stage's own `BLOCKED:` or `ESCALATE:` report is never the engine's.
pub fn refused_login(signal: AuthSignal<'_>) -> bool {
    match signal {
        AuthSignal::Failure { error, structured } => {
            if structured.is_some_and(names_provider_auth) {
                return true;
            }
            let lead = error.trim_start();
            let own = lead.starts_with(StageOutcome::BLOCKED_PREFIX)
                || lead.starts_with(StageOutcome::ESCALATE_PREFIX);
            !own && (error.contains(PROVIDER_AUTH) || error.contains(AUTH_FALLBACK_TEXT))
        }
        AuthSignal::BlockedEvent(reason) => {
            let lower = reason.to_ascii_lowercase();
            lower.contains(PROVIDER_AUTH)
                || (lower.starts_with("exhausted") && lower.contains("credentials"))
        }
        AuthSignal::BlockReason(reason) => {
            let field = |key: &str| reason.get(key).and_then(serde_json::Value::as_str);
            names_provider_auth(reason)
                || (field("block") == Some("exhausted") && field("class") == Some("credentials"))
        }
    }
}

/// Whether `value`, or the `error`, `failure` or `reason` object in it,
/// has `kind` or `class` `provider_auth`.
fn names_provider_auth(value: &serde_json::Value) -> bool {
    let kind_of = |v: &serde_json::Value| {
        ["kind", "class"]
            .iter()
            .any(|key| v.get(key).and_then(serde_json::Value::as_str) == Some(PROVIDER_AUTH))
    };
    kind_of(value)
        || ["error", "failure", "reason"]
            .iter()
            .filter_map(|key| value.get(key))
            .any(kind_of)
}

/// The outcome of a stage task Aether reports failed with `error` and
/// `structured`. A refused login is the engine's failure, not the agent's:
/// it is marked `infra` and worded so [`is_login_failure`] reads it.
pub fn task_failed(error: &str, structured: Option<&serde_json::Value>) -> StageOutcome {
    if !refused_login(AuthSignal::Failure { error, structured }) {
        return StageOutcome::Failed {
            error: error.to_owned(),
            infra: false,
        };
    }
    let error = match is_login_failure(error) {
        true => error.to_owned(),
        false => format!("{PROVIDER_AUTH}: {error}"),
    };
    assert!(is_login_failure(&error), "a refused login reads as one");
    StageOutcome::Failed { error, infra: true }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn refused_login_matches_every_name_aether_gives_a_refused_login() {
        let kinded = json!({"kind": "provider_auth", "provider": "claude-code"});
        let nested = json!({"error": {"kind": "provider_auth"}});
        let other = json!({"kind": "other"});
        let credentials = json!({"block": "exhausted", "class": "credentials", "detail": "x"});
        let classed = json!({"block": "exhausted", "class": "provider_auth"});
        let quota = json!({"block": "exhausted", "class": "usage_limit"});
        let failure = |error, structured| AuthSignal::Failure { error, structured };
        // Aether 1.4.5's names (docs/engines.md there): a task's `structured`,
        // a blocked agent's reason line and its row's class.
        let aether = json!({"kind": "provider_auth", "provider": "claude-code", "class": "auth"});
        let refused = "provider_auth: claude-code refused the sign-in; next probe 10:05";
        let table: [(AuthSignal<'_>, bool); 16] = [
            (
                failure("model error from claude-code: Auth: 401", Some(&aether)),
                true,
            ),
            (AuthSignal::BlockedEvent(refused), true),
            (failure("the turn ended", Some(&kinded)), true),
            (failure("x", Some(&nested)), true),
            (failure("provider_auth: claude-code refused", None), true),
            (
                failure("claude: Failed to authenticate. API Error: 401", None),
                true,
            ),
            (failure("BLOCKED: gh Failed to authenticate", None), false),
            (failure("ESCALATE: provider_auth is broken", None), false),
            (failure("tests failed", Some(&other)), false),
            (failure("tests failed", None), false),
            (
                AuthSignal::BlockedEvent("exhausted: claude-code credentials; next probe 10:05"),
                true,
            ),
            (
                AuthSignal::BlockedEvent("exhausted: claude-code provider_auth; next probe 10:05"),
                true,
            ),
            (
                AuthSignal::BlockedEvent("exhausted: codex usage_limit; next probe 10:05"),
                false,
            ),
            (AuthSignal::BlockReason(&credentials), true),
            (AuthSignal::BlockReason(&classed), true),
            (AuthSignal::BlockReason(&quota), false),
        ];
        for (signal, expected) in table {
            assert_eq!(refused_login(signal), expected, "{signal:?}");
        }
        assert!(!refused_login(AuthSignal::BlockedEvent(
            "waiting for task tsk_1"
        )));
    }

    #[test]
    fn a_refused_login_task_failure_is_the_engines_and_reads_as_a_login_failure() {
        let kinded = json!({"kind": "provider_auth"});
        let StageOutcome::Failed { error, infra } = task_failed("the turn ended", Some(&kinded))
        else {
            panic!("a failure stays one");
        };
        assert!(infra && is_login_failure(&error), "{error}");
        let own = task_failed("tests failed", None);
        let expected = StageOutcome::Failed {
            error: "tests failed".into(),
            infra: false,
        };
        assert_eq!(own, expected);
    }

    #[test]
    fn a_failed_or_expired_login_is_recognised_however_it_is_worded() {
        for error in [
            "model error from claude-code/opus: Auth: token expired",
            "Failed to authenticate. API Error: 401",
            "401 Unauthorized",
            "claude: Not logged in. Please run /login",
            "OAuth token has expired",
            "invalid credentials",
            "OAuth token for claude-code could not be refreshed",
            "provider_auth: the turn ended",
        ] {
            assert!(is_login_failure(error), "{error}");
        }
        for error in [
            "engine died",
            "RateLimit: slow down",
            "the author is unknown",
            "",
        ] {
            assert!(!is_login_failure(error), "{error}");
        }
    }
}
