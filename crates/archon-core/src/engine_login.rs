//! An engine whose login failed or expired, as its agent's failure words it.
//! Archon holds such an engine instead of failing its stages (ARCHITECTURE §7.3).

use crate::error::ArchonError;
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

/// A run of this many letters and digits, both, may be a secret (an OAuth or
/// API token); a model id has short runs. Letters alone need [`SECRET_LETTERS`].
const SECRET_RUN: usize = 16;
const SECRET_LETTERS: usize = 32;

/// A word assigned to one of these (lowercased, then `=` or `:`) is a secret.
const SECRET_KEYS: [&str; 5] = ["token", "key", "secret", "password", "authorization"];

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
            let message = engine_message(lead);
            !own && (leads_with(message, PROVIDER_AUTH) || leads_with(message, AUTH_FALLBACK_TEXT))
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

/// The heads Aether and its engines put before an engine's message: an
/// engine (`claude-code`, or `claude-code/opus`), Archon's client or an Aether code.
const ENGINE_HEADS: [&str; 5] = ["claude", "claude-code", "codex", "aether", "internal"];

/// `error` past the engine's own prefixes, as `claude-code: `, `aether: ` or
/// `model error from claude-code/opus: `; any other head, such as a test's
/// `postgres: `, is the stage's own words and is kept.
fn engine_message(error: &str) -> &str {
    let mut message = error;
    for _ in 0..2 {
        let Some((head, rest)) = message.split_once(": ") else {
            break;
        };
        let engine = head.split('/').next().unwrap_or(head);
        if !head.starts_with("model error from ") && !ENGINE_HEADS.contains(&engine) {
            break;
        }
        message = rest.trim_start();
    }
    assert!(message.len() <= error.len(), "a prefix is only taken off");
    message
}

/// Whether `message` starts with `word` as a whole phrase: what follows is
/// its end or `.`, `:` or `,`, not more words, as in "Failed to authenticate to".
fn leads_with(message: &str, word: &str) -> bool {
    let Some(rest) = message.strip_prefix(word) else {
        return false;
    };
    rest.chars().next().is_none_or(|c| ".:,".contains(c))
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

/// `text` with every word that may be a secret replaced by `[redacted]`, so
/// an engine's error can be logged and shown to the operator.
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let mut key = SecretKey::None;
    let mut assigned = false;
    for c in text.chars().chain(std::iter::once('\n')) {
        if is_word_char(c) {
            word.push(c);
            continue;
        }
        if !word.is_empty() {
            let after_key = key == SecretKey::Bearer || (key == SecretKey::Named && assigned);
            let secret = after_key || word.starts_with("sk-") || has_secret_run(&word);
            key = SecretKey::of(&word);
            assigned = false;
            out.push_str(if secret { "[redacted]" } else { word.as_str() });
            word.clear();
        }
        assigned |= c == '=' || c == ':';
        out.push(c);
    }
    out.pop();
    let mut words = out.split(|c: char| !is_word_char(c));
    assert!(!words.any(|w| w.starts_with("sk-")), "no API key survives");
    assert!(word.is_empty(), "the last word is written out too");
    out
}

/// An error from making, waking or restarting the orchestrator, read once:
/// [`EngineRefusal::of`] reads Aether's answer to the call that runs the
/// engine, so no caller matches or logs the provider's raw text itself.
#[derive(Debug)]
pub struct EngineRefusal {
    /// The error with the text it carries redacted (see [`redact`]).
    pub error: ArchonError,
    /// Whether it is the engine's refused login.
    pub login: bool,
    /// The call that knew which engine Aether refused held it already.
    pub held: bool,
}

impl EngineRefusal {
    /// Read `error`, Aether's answer to a wake, restart or create: the text
    /// inside its variant is classified, since the variant's own prefix
    /// (`invalid argument: `) or Aether's code (`unavailable: `) would hide
    /// the engine's words, and redacted.
    pub fn of(error: ArchonError) -> Self {
        let coded = matches!(error, ArchonError::Aether(_));
        let (error, text) = redact_error(error);
        let login = text.as_deref().is_some_and(|text| {
            let message = if coded { past_code(text) } else { text };
            refused_login(AuthSignal::Failure {
                error: message,
                structured: None,
            })
        });
        let shown = error.to_string();
        assert!(
            text.as_deref().is_none_or(|text| shown.contains(text)),
            "the error carries the redacted text"
        );
        assert!(!login || text.is_some(), "a login is read from the text");
        Self {
            error,
            login,
            held: false,
        }
    }
}

/// An error no engine answered (a store, a status read, a briefing): redacted
/// all the same, and never a login, whatever its words.
impl From<ArchonError> for EngineRefusal {
    fn from(error: ArchonError) -> Self {
        Self {
            login: false,
            ..Self::of(error)
        }
    }
}

impl From<EngineRefusal> for ArchonError {
    fn from(refusal: EngineRefusal) -> Self {
        refusal.error
    }
}

/// `text` of an `Aether` error past the reply code Archon's client puts
/// first (`unavailable: `, `internal: `); `provider_auth` is the kind itself.
fn past_code(text: &str) -> &str {
    let Some((code, rest)) = text.split_once(": ") else {
        return text;
    };
    let is_code = !code.is_empty() && code.chars().all(|c| c.is_ascii_lowercase() || c == '_');
    match is_code && code != PROVIDER_AUTH {
        true => rest.trim_start(),
        false => text,
    }
}

/// `error` with the text its variant carries redacted, and that text.
/// A variant with no free text (`Io`, `Design`) is kept as it is.
fn redact_error(error: ArchonError) -> (ArchonError, Option<String>) {
    type Wrap = fn(String) -> ArchonError;
    let (text, wrap): (String, Wrap) = match error {
        ArchonError::Aether(text) => (text, ArchonError::Aether),
        ArchonError::Protocol(text) => (text, ArchonError::Protocol),
        ArchonError::Unavailable(text) => (text, ArchonError::Unavailable),
        ArchonError::Invalid(text) => (text, ArchonError::Invalid),
        ArchonError::InvalidTransition(text) => (text, ArchonError::InvalidTransition),
        ArchonError::NotFound(text) => (text, ArchonError::NotFound),
        ArchonError::Pipeline(text) => (text, ArchonError::Pipeline),
        ArchonError::Policy(text) => (text, ArchonError::Policy),
        ArchonError::Forbidden(text) => (text, ArchonError::Forbidden),
        other => return (other, None),
    };
    let text = redact(&text);
    (wrap(text.clone()), Some(text))
}

/// What a word says of the word after it: `Bearer` gives a secret, a key
/// such as `token` does once `=` or `:` assigns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecretKey {
    None,
    Bearer,
    Named,
}

impl SecretKey {
    fn of(word: &str) -> Self {
        let lower = word.to_ascii_lowercase();
        if lower == "bearer" {
            return Self::Bearer;
        }
        match SECRET_KEYS.iter().any(|key| lower.ends_with(key)) {
            true => Self::Named,
            false => Self::None,
        }
    }
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-_./+".contains(c)
}

/// Whether `word` has a long run of letters and digits: [`SECRET_RUN`] of
/// both mixed, or [`SECRET_LETTERS`] of letters alone.
fn has_secret_run(word: &str) -> bool {
    word.split(|c: char| !c.is_ascii_alphanumeric()).any(|run| {
        let mixed = run.chars().any(|c| c.is_ascii_digit()) && run.len() >= SECRET_RUN;
        mixed || run.len() >= SECRET_LETTERS
    })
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
    let error = redact(error);
    let error = match is_login_failure(&error) {
        true => error,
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
        let table: [(AuthSignal<'_>, bool); 26] = [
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
            (failure("Failed to authenticate", None), true),
            (failure("claude-code: Failed to authenticate", None), true),
            (failure("Failed to authenticate to the db", None), false),
            (
                failure("tests failed: provider_auth parsing is broken", None),
                false,
            ),
            (
                failure("model error from claude-code/opus: provider_auth", None),
                true,
            ),
            (
                failure(
                    "integration test failed: Failed to authenticate to the db",
                    None,
                ),
                false,
            ),
            (failure("ESCALATE: provider_auth is broken", None), false),
            (
                failure(
                    "tests: integration: postgres: Failed to authenticate. 401",
                    None,
                ),
                false,
            ),
            (
                failure("tests: postgres: Failed to authenticate. 401", None),
                false,
            ),
            (failure("db: Failed to authenticate", None), false),
            (
                failure("aether: claude-code/opus: Failed to authenticate", None),
                true,
            ),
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

    /// Each way Aether's client words a refused wake, restart or creation:
    /// its codes map to these variants, each with its own display prefix.
    #[test]
    fn an_engine_refusal_is_read_from_the_text_inside_every_variant() {
        let auth = "aether: provider_auth: claude-code refused; token=sk-ant-oat01-x9";
        let legacy = "aether: model error from claude-code/opus: Failed to authenticate. 401";
        let other = "aether: agent agt_1 is not failed";
        type Wrap = fn(String) -> ArchonError;
        let variants: [Wrap; 9] = [
            ArchonError::Aether,
            ArchonError::Invalid,
            ArchonError::InvalidTransition,
            ArchonError::NotFound,
            ArchonError::Protocol,
            ArchonError::Unavailable,
            ArchonError::Pipeline,
            ArchonError::Policy,
            ArchonError::Forbidden,
        ];
        for wrap in variants {
            for (text, login) in [(auth, true), (legacy, true), (other, false)] {
                let read = EngineRefusal::of(wrap(text.to_owned()));
                let shown = read.error.to_string();
                assert_eq!(read.login, login, "{shown}");
                assert!(!shown.contains("sk-ant"), "redacted: {shown}");
            }
        }
        let internal = EngineRefusal::of(ArchonError::Aether(
            "internal: provider_auth: claude-code refused the sign-in".into(),
        ));
        assert!(internal.login, "an Aether code before the kind");
        let store = EngineRefusal::of(ArchonError::Store("Failed to authenticate".into()));
        assert!(!store.login, "a store error is never the engine's");
        for coded in [
            "unavailable: provider_auth: claude-code refused the sign-in",
            "unavailable: model error from claude-code/opus: Failed to authenticate. 401",
            "incompatible: claude-code: Failed to authenticate",
        ] {
            let read = EngineRefusal::of(ArchonError::Aether(coded.into()));
            assert!(read.login, "past any Aether code: {coded}");
        }
        let unanswered = EngineRefusal::from(ArchonError::Aether(
            "internal: provider_auth: token=sk-ant-oat01-x9".into(),
        ));
        assert!(
            !unanswered.login && !unanswered.held,
            "no engine answered it"
        );
        assert!(
            !unanswered.error.to_string().contains("sk-ant"),
            "redacted too"
        );
    }

    #[test]
    fn redact_hides_what_may_be_a_token_and_keeps_the_words() {
        let error = "Failed to authenticate. API Error: 401 Bearer sk-ant-oat01-AbC9xYz \
                     token=eyJhbGciOiJIUzI1NiJ9abc123 for claude-code/opus-5-5";
        let shown = redact(error);
        assert!(
            !shown.contains("sk-ant") && !shown.contains("eyJhbG"),
            "{shown}"
        );
        assert!(shown.starts_with("Failed to authenticate. API Error: 401 Bearer [redacted]"));
        assert!(shown.ends_with("for claude-code/opus-5-5"), "{shown}");
        assert_eq!(
            redact("provider_auth: claude-code refused"),
            "provider_auth: claude-code refused"
        );
        for leak in [
            "token=sk-ant-abc-xyz",
            "x token=sk-example",
            "Authorization: Bearer abcdefgh",
        ] {
            let shown = redact(leak);
            assert!(
                !shown.contains("sk-") && !shown.contains("abcdefgh"),
                "{shown}"
            );
        }
        assert!(!redact("ask-ant-x sk-ant-y").contains("sk-ant-y"));
        assert_eq!(redact("OAuth token has expired"), "OAuth token has expired");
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
