//! The operator's citation behind a direct item's `autonomy.escalate = off`:
//! its build goes ahead on risky work instead of escalating, and every
//! surface that shows the item says the operator accepted the risk.

use serde::{Deserialize, Serialize};

use crate::Timestamp;
use crate::authority::{OperatorChannel, OperatorMessage};

/// Longest quote kept; the operator's message is verified in full before.
pub const MAX_QUOTE_CHARS: usize = 1000;

/// Who accepted the risk, where and when, as archond verified it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RiskAcceptance {
    /// Where the operator said it.
    pub channel: OperatorChannel,
    /// The operator inbox sequence cited; `None` from the operator's CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox: Option<u64>,
    /// The operator's words, verbatim (clipped to [`MAX_QUOTE_CHARS`]).
    pub quote: String,
    /// `operator`, or the GitHub login with operator standing.
    pub who: String,
    /// When the operator said it.
    pub said_at: Timestamp,
    /// When archond recorded it on the item.
    pub set_at: Timestamp,
}

impl RiskAcceptance {
    /// The citation of a verified operator message, quoting `quote` from it.
    pub fn cited(message: &OperatorMessage, quote: &str, now: Timestamp) -> Self {
        assert!(!quote.trim().is_empty(), "a verified citation quotes words");
        assert!(message.at <= now, "an operator message precedes its use");
        let who = match &message.channel {
            OperatorChannel::Github { login, .. } => login.clone(),
            _ => "operator".to_owned(),
        };
        let inbox = (message.channel != OperatorChannel::Cli).then_some(message.seq);
        Self {
            channel: message.channel.clone(),
            inbox,
            quote: clip(quote.trim()),
            who,
            said_at: message.at,
            set_at: now,
        }
    }

    /// The operator's own `archon` CLI or TUI set it: the call is the citation.
    pub fn from_cli(now: Timestamp) -> Self {
        Self {
            channel: OperatorChannel::Cli,
            inbox: None,
            quote: "escalate=off".to_owned(),
            who: "operator".to_owned(),
            said_at: now,
            set_at: now,
        }
    }

    /// `inbox 14`, the GitHub thread's URL, or `operator CLI`.
    pub fn cite(&self) -> String {
        match (&self.channel, self.inbox) {
            (
                OperatorChannel::Github {
                    repository, number, ..
                },
                _,
            ) => {
                format!("https://github.com/{repository}/issues/{number}")
            }
            (_, Some(seq)) => format!("inbox {seq}"),
            (_, None) => "operator CLI".to_owned(),
        }
    }

    /// One line every surface showing the item uses.
    pub fn line(&self) -> String {
        format!("risk accepted by operator ({})", self.cite())
    }

    /// The citation in full, for the stage prompt: where, who, when, the quote.
    pub fn describe(&self) -> String {
        let quote = self.quote.split_whitespace().collect::<Vec<_>>().join(" ");
        format!(
            "{}, {} at {}: \"{quote}\"",
            self.cite(),
            self.who,
            self.said_at.format("%Y-%m-%d %H:%M UTC")
        )
    }
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_QUOTE_CHARS) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(channel: OperatorChannel) -> OperatorMessage {
        OperatorMessage {
            agent: None,
            seq: 14,
            channel,
            text: "it is a POC, build it on direct and accept the risk".into(),
            at: crate::now() - chrono::Duration::minutes(5),
        }
    }

    #[test]
    fn a_chat_citation_names_its_inbox_and_quotes_the_operator() {
        let now = crate::now();
        let cited = RiskAcceptance::cited(
            &message(OperatorChannel::AetherChat),
            " build it on direct and accept the risk ",
            now,
        );
        assert_eq!(cited.cite(), "inbox 14");
        assert_eq!(cited.line(), "risk accepted by operator (inbox 14)");
        assert_eq!(cited.who, "operator");
        assert_eq!(cited.quote, "build it on direct and accept the risk");
        assert!(
            cited
                .describe()
                .contains("\"build it on direct and accept the risk\"")
        );
        assert_eq!(RiskAcceptance::from_cli(now).cite(), "operator CLI");
    }

    #[test]
    fn a_github_citation_names_its_thread_and_login() {
        let repository: crate::github::GithubRepo = serde_json::from_str("\"o/r\"").unwrap();
        let channel = OperatorChannel::Github {
            repository,
            number: 7,
            login: "lead".into(),
        };
        let cited = RiskAcceptance::cited(&message(channel), "accept the risk", crate::now());
        assert_eq!(cited.cite(), "https://github.com/o/r/issues/7");
        assert_eq!(cited.who, "lead");
        let long = "x".repeat(MAX_QUOTE_CHARS + 5);
        let clipped = clip(&long);
        assert_eq!(clipped.chars().count(), MAX_QUOTE_CHARS + 1);
    }
}
