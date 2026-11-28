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

/// What Archon says of an engine's refused login, in place of its words.
pub const LOGIN_REFUSED: &str = "provider_auth: the engine refused its login";

/// An engine's failure as Archon shows it: a fixed class, never the
/// engine's own words, which may hold a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineErrorClass {
    /// The engine refused its login (see [`LOGIN_REFUSED`]).
    Login,
    /// The disk the engine wrote to is full (see [`DISK_FULL_WORDS`]).
    DiskFull,
    /// One of Aether's model error classes, as `RateLimit`.
    Model(&'static str),
    /// Any other engine failure.
    Unclassified,
}

impl EngineErrorClass {
    /// The fixed words shown for this class. They keep what the retry reads:
    /// a disk-full marker, or the class as Aether words it (`RateLimit:`).
    pub fn describe(self) -> String {
        match self {
            Self::Login => LOGIN_REFUSED.to_owned(),
            Self::DiskFull => "the engine failed: no space left on device".to_owned(),
            Self::Model(class) => {
                format!("the engine failed with {class}: (its words are not shown)")
            }
            Self::Unclassified => "the engine failed (unclassified)".to_owned(),
        }
    }
}

/// What a full disk says (`ENOSPC`, `SQLITE_FULL`), as the daemon's disk check reads it.
const DISK_FULL_WORDS: [&str; 4] = [
    "no space left on device",
    "enospc",
    "database or disk is full",
    "diskfull",
];

/// Model error classes a message without one names in prose, as a native
/// engine's `API Error: 529 Overloaded` does.
const PROSE_CLASSES: [(&str, &str); 3] = [
    ("overloaded", "Overloaded"),
    ("rate limit", "RateLimit"),
    ("usage limit", "UsageLimit"),
];

/// The class of `text` when it carries an engine's words; `None` for text
/// with none, as Aether's own `agent agt_1 is not failed`. Only Aether's exact
/// wrapper is read as a refused login (see [`aether_login_text`]); any text
/// that mentions an engine's failure is classed, so it is never echoed.
pub fn classify(text: &str) -> Option<EngineErrorClass> {
    let native = NATIVE_ENGINES
        .iter()
        .any(|engine| text.contains(&format!("{engine} failed")));
    if !native && !text.contains("model error from ") {
        return None;
    }
    let body = WIRE_CODES
        .iter()
        .find_map(|code| text.strip_prefix(code)?.strip_prefix(": "))
        .unwrap_or(text);
    let detail = engine_detail(body);
    if let Some((class, message)) = detail
        && (class == Some("Auth") || says_login_refused(message))
    {
        return Some(EngineErrorClass::Login);
    }
    let lower = body.to_ascii_lowercase();
    if DISK_FULL_WORDS.iter().any(|word| lower.contains(word)) {
        return Some(EngineErrorClass::DiskFull);
    }
    let named = match detail {
        Some((Some(class), _)) => MODEL_ERROR_CLASSES.iter().find(|known| **known == class),
        _ => None,
    };
    let prose = || {
        PROSE_CLASSES
            .iter()
            .find(|(word, _)| lower.contains(word))
            .map(|(_, class)| class)
    };
    Some(
        named
            .or_else(prose)
            .map_or(EngineErrorClass::Unclassified, |class| {
                EngineErrorClass::Model(class)
            }),
    )
}

/// [`classify`]'s fixed words for `text`, which may carry an engine's: a
/// text with none is still not echoed, as it came from an engine's agent.
pub fn shown_class(text: &str) -> String {
    classify(text)
        .unwrap_or(EngineErrorClass::Unclassified)
        .describe()
}

/// `text` with an engine's words replaced by their class's fixed words; text
/// with none (Archon's or an agent's own) is kept.
pub fn engine_safe(text: &str) -> String {
    classify(text).map_or_else(|| text.to_owned(), EngineErrorClass::describe)
}

/// Whether `text` is an older Aether's refused login, in Aether's exact
/// wording and no other: an optional [`WIRE_CODES`] code, then the engine's
/// wrapper (`model error from <provider>/<model>: ` with an optional model
/// error class, or `<native engine> failed: `), then the class `Auth` or a
/// login phrase (see [`says_login_refused`]). A stage's own text, as
/// `tests: Failed to authenticate`, never has that wrapper.
fn aether_login_text(text: &str) -> bool {
    classify(text) == Some(EngineErrorClass::Login)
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

/// An error from making, waking or restarting the orchestrator, read once:
/// [`EngineRefusal::of`] reads Aether's answer to the call that runs the
/// engine, so no caller matches or logs the provider's raw text itself.
#[derive(Debug)]
pub struct EngineRefusal {
    /// The error, an engine's words in it replaced (see [`classify`]).
    pub error: ArchonError,
    /// Whether it is the engine's refused login.
    pub login: bool,
    /// The provider whose hold this refusal applied, set only by the call
    /// that applied it ([`EngineRefusal::held_on`]); `None` when none did.
    pub held: Option<String>,
}

impl EngineRefusal {
    /// Read `error`, Aether's answer to a wake, restart or create. The raw
    /// text inside its variant is classified first, since the variant's own
    /// prefix (`invalid argument: `) would hide the reply's code; text that
    /// carries an engine's words is then replaced by its class's fixed words.
    pub fn of(error: ArchonError) -> Self {
        let (raw, wrap) = match split_error(error) {
            Ok(split) => split,
            Err(no_text) => return Self::plain(no_text),
        };
        let class = classify(&raw);
        let login = class == Some(EngineErrorClass::Login);
        let shown = class.map_or(raw, EngineErrorClass::describe);
        assert!(
            !login || shown == LOGIN_REFUSED,
            "a login shows fixed words"
        );
        assert!(
            class.is_none() || !shown.contains("model error from"),
            "no engine's words are kept"
        );
        Self {
            error: wrap(shown),
            login,
            held: None,
        }
    }

    fn plain(error: ArchonError) -> Self {
        Self {
            error,
            login: false,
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

    /// The error as shown, for a caller that makes no decision on the hold.
    pub fn into_error(self) -> ArchonError {
        self.error
    }
}

/// An error no engine answered (a store, a status read, a briefing): shown
/// as [`EngineRefusal::of`] shows it, never a login whatever its words, and held on nothing.
impl From<ArchonError> for EngineRefusal {
    fn from(error: ArchonError) -> Self {
        Self {
            login: false,
            ..Self::of(error)
        }
    }
}

/// The text `error`'s variant carries and the variant, to wrap the text
/// shown; `Err` gives back a variant with no free text (`Io`, `Store`).
type Wrap = fn(String) -> ArchonError;
fn split_error(error: ArchonError) -> Result<(String, Wrap), ArchonError> {
    let split: (String, Wrap) = match error {
        ArchonError::Aether(text) => (text, ArchonError::Aether),
        ArchonError::Protocol(text) => (text, ArchonError::Protocol),
        ArchonError::Unavailable(text) => (text, ArchonError::Unavailable),
        ArchonError::Invalid(text) => (text, ArchonError::Invalid),
        ArchonError::InvalidTransition(text) => (text, ArchonError::InvalidTransition),
        ArchonError::NotFound(text) => (text, ArchonError::NotFound),
        ArchonError::Pipeline(text) => (text, ArchonError::Pipeline),
        ArchonError::Policy(text) => (text, ArchonError::Policy),
        ArchonError::Forbidden(text) => (text, ArchonError::Forbidden),
        other => return Err(other),
    };
    Ok(split)
}

/// The outcome of a stage task Aether reports failed with `error` and
/// `structured`. A refused login is the engine's failure, not the agent's:
/// it is marked `infra` and shown as [`LOGIN_REFUSED`], never the engine's
/// words, so [`is_login_failure`] reads it and no secret in them is kept.
pub fn task_failed(error: &str, structured: Option<&serde_json::Value>) -> StageOutcome {
    if !refused_login(AuthSignal::Failure { error, structured }) {
        return StageOutcome::Failed {
            error: engine_safe(error),
            infra: false,
        };
    }
    let error = LOGIN_REFUSED.to_owned();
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
        let table: &[(&str, bool)] = &[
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
        for &(text, expected) in table {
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
        let context = "aether: tests: postgres: Failed to authenticate. 401";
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
                assert!(!shown.contains("sk-ant"), "not echoed: {shown}");
                assert_eq!(login, shown.contains(LOGIN_REFUSED), "{shown}");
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
            "not echoed either"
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
        assert!(held.into_error().to_string().contains(LOGIN_REFUSED));
    }

    /// Values a heuristic redactor let through: a token, a word that is
    /// also prose, and a value after prose following a key.
    const SECRETS: [&str; 4] = ["sk-ant-oat01-x9", "account", "please", "hunter2"];

    fn engine_texts() -> [String; 4] {
        let tail = "token=sk-ant-oat01-x9 password account, key please, token is hunter2";
        [
            format!("model error from claude-code/opus: Failed to authenticate. {tail}"),
            format!("unavailable: claude-code failed: Failed to authenticate. {tail}"),
            format!("model error from claude-code/opus: RateLimit: {tail}"),
            format!("aether: turn ended: codex failed: {tail}"),
        ]
    }

    #[test]
    fn no_engine_words_reach_what_archon_shows() {
        for text in engine_texts() {
            let shown = [
                EngineRefusal::of(ArchonError::Aether(text.clone()))
                    .into_error()
                    .to_string(),
                EngineRefusal::from(ArchonError::Invalid(text.clone()))
                    .into_error()
                    .to_string(),
                shown_class(&text),
            ];
            for shown in shown {
                assert!(
                    SECRETS.iter().all(|s| !shown.contains(s)),
                    "{text} -> {shown}"
                );
            }
        }
        let kinded = json!({"kind": "provider_auth"});
        let StageOutcome::Failed { error, .. } = task_failed(&engine_texts()[3], Some(&kinded))
        else {
            panic!("a failure stays one");
        };
        assert_eq!(error, LOGIN_REFUSED, "a refused login shows fixed words");
        for text in engine_texts() {
            let StageOutcome::Failed { error, .. } = task_failed(&text, None) else {
                panic!("a failure stays one");
            };
            assert!(SECRETS.iter().all(|s| !error.contains(s)), "{error}");
        }
        assert_eq!(
            engine_safe("tests failed"),
            "tests failed",
            "an agent's own words"
        );
        assert_eq!(
            shown_class("turn ended"),
            "the engine failed (unclassified)"
        );
    }

    #[test]
    fn an_engine_failure_is_shown_by_its_class() {
        let table = [
            (
                "claude-code failed: Failed to authenticate",
                Some(EngineErrorClass::Login),
            ),
            (
                "model error from p/m: RateLimit: slow down",
                Some(EngineErrorClass::Model("RateLimit")),
            ),
            (
                "model error from p/m: Fancy: x",
                Some(EngineErrorClass::Unclassified),
            ),
            (
                "tests: claude-code failed: x",
                Some(EngineErrorClass::Unclassified),
            ),
            (
                "model error from p/m: Unknown: write: No space left on device",
                Some(EngineErrorClass::DiskFull),
            ),
            (
                "claude-code failed: API Error: 529 Overloaded",
                Some(EngineErrorClass::Model("Overloaded")),
            ),
            ("agent agt_1 is not failed", None),
        ];
        for (text, class) in table {
            assert_eq!(classify(text), class, "{text}");
        }
    }

    #[test]
    fn the_fixed_words_keep_what_the_retry_reads() {
        let table = [
            ("model error from p/m: RateLimit: hunter2", "ratelimit:"),
            ("model error from p/m: UsageLimit: hunter2", "usagelimit:"),
            (
                "model error from p/m: no space left on device hunter2",
                "no space left on device",
            ),
        ];
        for (text, marker) in table {
            let StageOutcome::Failed { error, infra } = task_failed(text, None) else {
                panic!("a failure stays one");
            };
            assert!(!infra && !error.contains("hunter2"), "{error}");
            assert!(error.to_ascii_lowercase().contains(marker), "{error}");
            assert!(!is_login_failure(&error), "{error}");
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
