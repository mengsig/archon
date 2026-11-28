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

/// A word assigned to one of these (lowercased, then `=` or `:`) is a secret,
/// as is one after it that is not plain prose (see [`is_prose_word`]).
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
/// "Failed to authenticate" in its own wording (see [`aether_login_text`]),
/// and a suspension `exhausted` on `credentials`.
pub fn refused_login(signal: AuthSignal<'_>) -> bool {
    match signal {
        AuthSignal::Failure { error, structured } => {
            structured.is_some_and(names_provider_auth) || aether_login_text(error)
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

/// The codes of Aether's error replies, as archon-aether's `From<ErrorReply>`
/// puts them before the message; `aether` heads the variants it maps a code to.
const WIRE_CODES: [&str; 9] = [
    "aether",
    "incompatible",
    "unauthorized",
    "not_found",
    "invalid_transition",
    "invalid_argument",
    "unavailable",
    "internal",
    "history_expired",
];

/// Aether's native engines: a turn one fails ends `<engine> failed: <message>`.
const NATIVE_ENGINES: [&str; 2] = ["claude-code", "codex"];

/// Aether's model error classes, as a model error's text leads with one.
const MODEL_ERROR_CLASSES: [&str; 14] = [
    "Auth",
    "Permission",
    "RateLimit",
    "QuotaExhausted",
    "UsageLimit",
    "Overloaded",
    "ContextLimit",
    "InvalidRequest",
    "NotFound",
    "Network",
    "Timeout",
    "Cancelled",
    "Server",
    "Unknown",
];

/// Phrases of Aether's own Auth list that, inside its wrapper, say the
/// engine's login was refused; a bare `401` is not one.
const LOGIN_PHRASES: [&str; 2] = ["oauth session expired", "please run /login"];

/// Whether `text` is an older Aether's refused login, in Aether's exact
/// wording and no other: an optional [`WIRE_CODES`] code, then the engine's
/// wrapper (`model error from <provider>/<model>: ` with an optional model
/// error class, or `<native engine> failed: `), then the class `Auth` or a
/// login phrase (see [`says_login_refused`]). A stage's own text, as
/// `tests: Failed to authenticate`, never has that wrapper.
fn aether_login_text(text: &str) -> bool {
    let body = WIRE_CODES
        .iter()
        .find_map(|code| text.strip_prefix(code)?.strip_prefix(": "))
        .unwrap_or(text);
    let Some((class, message)) = engine_detail(body) else {
        return false;
    };
    assert!(message.len() < text.len(), "a wrapper is taken off");
    class == Some("Auth") || says_login_refused(message)
}

/// Whether an engine's `message` says its login was refused: it leads with
/// "Failed to authenticate", an OAuth token "could not be refreshed", or it
/// has one of [`LOGIN_PHRASES`].
fn says_login_refused(message: &str) -> bool {
    if leads_with(message, AUTH_FALLBACK_TEXT) {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    let refresh = lower
        .find("oauth token")
        .is_some_and(|at| lower[at..].contains("could not be refreshed"));
    refresh || LOGIN_PHRASES.iter().any(|phrase| lower.contains(phrase))
}

/// The model error class and message of `body`, past its engine's wrapper;
/// `None` when `body` has none of Aether's wrappers, or names a class Aether lacks.
fn engine_detail(body: &str) -> Option<(Option<&str>, &str)> {
    if let Some(rest) = body.strip_prefix("model error from ") {
        let (link, detail) = rest.split_once(": ")?;
        if link.is_empty() || link.contains(char::is_whitespace) {
            return None;
        }
        return match detail
            .split_once(": ")
            .filter(|(head, _)| is_class_word(head))
        {
            Some((class, message)) if MODEL_ERROR_CLASSES.contains(&class) => {
                Some((Some(class), message))
            }
            Some(_) => None,
            None => Some((None, detail)),
        };
    }
    let message = NATIVE_ENGINES
        .iter()
        .find_map(|engine| body.strip_prefix(engine)?.strip_prefix(" failed: "))?;
    Some((None, message))
}

/// Whether `head` is worded as a model error class is (`RateLimit`): one
/// capitalised word of letters and digits, unlike a message's own words.
fn is_class_word(head: &str) -> bool {
    let mut chars = head.chars();
    let capital = chars.next().is_some_and(|c| c.is_ascii_uppercase());
    capital && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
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
            let prose = key == SecretKey::Named && !assigned && is_prose_word(&word);
            let after_key = key != SecretKey::None && !prose;
            let secret = after_key || word.starts_with("sk-") || has_secret_run(&word);
            key = match SecretKey::of(&word) {
                SecretKey::None if prose && !word.ends_with('.') => key,
                next => next,
            };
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
    /// The provider whose hold this refusal applied, set only by the call
    /// that applied it ([`EngineRefusal::held_on`]); `None` when none did.
    pub held: Option<String>,
}

impl EngineRefusal {
    /// Read `error`, Aether's answer to a wake, restart or create: the text
    /// inside its variant is classified, since the variant's own prefix
    /// (`invalid argument: `) would hide the reply's code and the engine's
    /// words, and redacted.
    pub fn of(error: ArchonError) -> Self {
        let (error, raw) = redact_error(error);
        // Read before redacting: a hidden word ("token: could") may be the signal.
        let login = raw.as_deref().is_some_and(aether_login_text);
        let shown = error.to_string();
        assert!(
            raw.as_deref()
                .is_none_or(|raw| shown.contains(&redact(raw))),
            "the error carries the redacted text"
        );
        assert!(!login || raw.is_some(), "a login is read from the text");
        Self {
            error,
            login,
            held: None,
        }
    }

    /// This refused login, now that `provider`'s hold covers it.
    pub fn held_on(self, provider: &str) -> Self {
        assert!(self.login, "only a refused login is held");
        assert!(!provider.is_empty(), "a hold names its provider");
        Self {
            held: Some(provider.to_owned()),
            ..self
        }
    }

    /// The redacted error, for a caller that makes no decision on the hold.
    pub fn into_error(self) -> ArchonError {
        self.error
    }
}

/// An error no engine answered (a store, a status read, a briefing): redacted
/// all the same, never a login whatever its words, and held on nothing.
impl From<ArchonError> for EngineRefusal {
    fn from(error: ArchonError) -> Self {
        Self {
            login: false,
            ..Self::of(error)
        }
    }
}

/// `error` with the text its variant carries redacted, and that text as it
/// was, to classify only. A variant with no free text (`Io`, `Design`) is kept.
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
    (wrap(redact(&text)), Some(text))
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

/// Words an engine's prose puts after a key such as `token` ("token has
/// expired", "API key · Please run /login"). Only these are kept there, and
/// the key's value may still follow them, up to a sentence's end.
const PROSE_AFTER_KEY: [&str; 46] = [
    "/login",
    "a",
    "account",
    "an",
    "and",
    "are",
    "be",
    "been",
    "can",
    "cannot",
    "could",
    "does",
    "existing",
    "expired",
    "expires",
    "for",
    "from",
    "has",
    "have",
    "in",
    "invalid",
    "is",
    "may",
    "missing",
    "must",
    "needs",
    "new",
    "not",
    "of",
    "on",
    "or",
    "please",
    "provided",
    "refresh",
    "refreshed",
    "rejected",
    "required",
    "revoked",
    "run",
    "the",
    "this",
    "to",
    "was",
    "were",
    "with",
    "your",
];

/// Whether `word`, after a key such as `token` with no `=` or `:`, is one of
/// [`PROSE_AFTER_KEY`]; any other word there may be the key's value.
fn is_prose_word(word: &str) -> bool {
    let lower = word.trim_end_matches('.').to_ascii_lowercase();
    PROSE_AFTER_KEY.contains(&lower.as_str())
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
        let table: Vec<(AuthSignal<'_>, bool)> = vec![
            (failure("the turn ended", Some(&aether)), true),
            (failure("the turn ended", Some(&kinded)), true),
            (failure("x", Some(&nested)), true),
            (failure("tests failed", Some(&other)), false),
            (failure("tests failed", None), false),
            (AuthSignal::BlockedEvent(refused), true),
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
            (AuthSignal::BlockedEvent("waiting for task tsk_1"), false),
            (AuthSignal::BlockReason(&credentials), true),
            (AuthSignal::BlockReason(&classed), true),
            (AuthSignal::BlockReason(&quota), false),
        ];
        for (signal, expected) in table {
            assert_eq!(refused_login(signal), expected, "{signal:?}");
        }
    }

    /// An older Aether's text is read in its exact wrapper only, so no
    /// stage's own words (a test's `postgres: `) ever pause a provider.
    #[test]
    fn an_older_aethers_login_text_is_read_in_its_exact_wording_only() {
        let table: [(&str, bool); 43] = [
            (
                "model error from claude-code/opus: Failed to authenticate. API Error: 401",
                true,
            ),
            (
                "model error from claude-code/opus: Failed to authenticate",
                true,
            ),
            (
                "model error from claude-code/opus: Unknown: Failed to authenticate. 401",
                true,
            ),
            (
                "model error from claude-code/opus: Auth: token expired",
                true,
            ),
            ("model error from claude-code: Auth: 401", true),
            (
                "claude-code failed: Failed to authenticate. API Error: 401 Invalid bearer token",
                true,
            ),
            ("codex failed: Failed to authenticate", true),
            (
                "unavailable: model error from claude-code/opus: Failed to authenticate",
                true,
            ),
            ("internal: claude-code failed: Failed to authenticate", true),
            (
                "aether: claude-code failed: Failed to authenticate, 401",
                true,
            ),
            ("invalid_argument: model error from codex/o4: Auth: x", true),
            (
                "claude-code failed: Failed to authenticate: OAuth session expired and could \
                 not be refreshed",
                true,
            ),
            (
                "claude-code failed: Your OAuth session expired. Please run /login",
                true,
            ),
            (
                "claude-code failed: OAuth token for this account could not be refreshed: x",
                true,
            ),
            (
                "claude-code failed: Invalid API key · Please run /login",
                true,
            ),
            (
                "unavailable: model error from claude-code/opus: Unknown: OAuth session expired",
                true,
            ),
            (
                "internal: claude-code failed: OAuth token: could not be refreshed",
                true,
            ),
            ("claude-code failed: API Error: 401", false),
            ("model error from claude-code/opus: Server: 401", false),
            ("OAuth session expired. Please run /login", false),
            (
                "tests: OAuth token for the db could not be refreshed",
                false,
            ),
            (
                "model error from claude-code/opus: RateLimit: slow down",
                false,
            ),
            (
                "model error from claude-code/opus: Fancy: Failed to authenticate",
                false,
            ),
            ("model error from p/m: Fancy: OAuth session expired", false),
            (
                "model error from claude-code/opus: Error: Please run /login",
                false,
            ),
            ("model error from p/m: Auth2: Failed to authenticate", false),
            (
                "model error from p/m: New_Class: OAuth session expired",
                false,
            ),
            (
                "model error from claude code: Failed to authenticate",
                false,
            ),
            ("model error from : Failed to authenticate", false),
            (
                "claude-code failed: Failed to authenticate to the db",
                false,
            ),
            ("claude-code failed: rate limited", false),
            ("Failed to authenticate", false),
            ("Failed to authenticate. API Error: 401", false),
            ("claude-code: Failed to authenticate", false),
            ("claude: Failed to authenticate. API Error: 401", false),
            ("aether: claude-code/opus: Failed to authenticate", false),
            ("provider_auth: claude-code refused", false),
            ("tests: postgres: Failed to authenticate. 401", false),
            (
                "tests: integration: postgres: Failed to authenticate. 401",
                false,
            ),
            ("tests: claude-code failed: Failed to authenticate", false),
            (
                "postgres: model error from claude-code/opus: Failed to authenticate",
                false,
            ),
            ("unavailable: tests: Failed to authenticate", false),
            ("BLOCKED: claude-code failed: Failed to authenticate", false),
            (
                "ESCALATE: model error from claude-code/opus: Auth: x",
                false,
            ),
        ];
        for (text, expected) in table {
            let signal = AuthSignal::Failure {
                error: text,
                structured: None,
            };
            assert_eq!(refused_login(signal), expected, "{text}");
        }
    }

    /// Each way Aether's client words a refused wake, restart or creation:
    /// its codes map to these variants, each with its own display prefix.
    #[test]
    fn an_engine_refusal_is_read_from_the_text_inside_every_variant() {
        let legacy = "aether: model error from claude-code/opus: Failed to authenticate. \
                      token=sk-ant-oat01-x9";
        let native = "unavailable: claude-code failed: Failed to authenticate. sk-ant-oat01-x9";
        let hidden = "internal: claude-code failed: OAuth token: could not be refreshed";
        let other = "aether: agent agt_1 is not failed";
        let context = "aether: tests: postgres: Failed to authenticate. sk-ant-oat01-x9";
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
            for (text, login) in [
                (legacy, true),
                (native, true),
                (hidden, true),
                (other, false),
                (context, false),
            ] {
                let read = EngineRefusal::of(wrap(text.to_owned()));
                let shown = read.error.to_string();
                assert_eq!((read.login, read.held.as_deref()), (login, None), "{shown}");
                assert!(!shown.contains("sk-ant"), "redacted: {shown}");
            }
        }
        let store = EngineRefusal::of(ArchonError::Store("Failed to authenticate".into()));
        assert!(!store.login, "a store error is never the engine's");
        let unanswered = EngineRefusal::from(ArchonError::Aether(
            "internal: claude-code failed: Failed to authenticate token=sk-ant-oat01-x9".into(),
        ));
        assert!(
            !unanswered.login && unanswered.held.is_none(),
            "no engine answered it"
        );
        assert!(
            !unanswered.into_error().to_string().contains("sk-ant"),
            "redacted too"
        );
    }

    #[test]
    fn a_hold_names_the_provider_it_was_applied_on() {
        let refused = EngineRefusal::of(ArchonError::Aether(
            "unavailable: claude-code failed: Failed to authenticate".into(),
        ));
        assert!(
            refused.login && refused.held.is_none(),
            "read, not yet held"
        );
        let held = refused.held_on("claude-code");
        assert_eq!(held.held.as_deref(), Some("claude-code"));
        assert!(
            held.into_error()
                .to_string()
                .contains("Failed to authenticate")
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
        let prose = "Invalid API key · Please run /login";
        assert_eq!(redact(prose), prose, "prose after a key is kept");
        for kept_prose in [
            "OAuth token for this account could not be refreshed",
            "OAuth token has expired. Please obtain a new token or refresh your existing token.",
            "OAuth token has expired. Hello there",
        ] {
            assert_eq!(redact(kept_prose), kept_prose);
        }
        for value in [
            "the token abcdefghijklmnop was refused",
            "token 0123456789",
            "secret Zm9vYmFy here",
            "key AbCdEf.",
            "token hunter",
            "password swordfish",
            "password is swordfish",
            "the token is hunter",
            "API key for this account is Zm9vYmFy",
        ] {
            let shown = redact(value);
            let kept = [
                "abcdefghijklmnop",
                "0123456789",
                "Zm9vYmFy",
                "AbCdEf",
                "hunter",
                "swordfish",
            ];
            assert!(kept.iter().all(|v| !shown.contains(v)), "{shown}");
            assert!(shown.contains("[redacted]"), "{shown}");
        }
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
