//! What never goes into an issue or a review note: local paths and credential-shaped words.
//! The repository's own `gh` token is redacted before this.

use archon_core::repo::Repo;
use archon_core::run::PipelineRun;

use crate::context::DaemonContext;

const SECRET_PREFIXES: [&str; 14] = [
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "sk-",
    "AKIA",
    "AIza",
    "xoxa-",
    "xoxb-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
];
const SECRET_KEYS: [&str; 5] = ["password=", "passwd=", "secret=", "api_key=", "token="];
const LOCAL_ROOTS: [&str; 10] = [
    "/home/", "/Users/", "/root/", "/tmp/", "/var/", "/opt/", "/srv/", "/mnt/", "/run/", "~/",
];
const SECRET: &str = "[redacted]";
const PATH: &str = "<local path>";

/// The directories whose paths read as repository paths, and the daemon's own.
pub(super) struct Roots {
    inside: [String; 2],
    data: String,
}

impl Roots {
    pub(super) fn new(ctx: &DaemonContext, repo: &Repo, run: &PipelineRun) -> Self {
        let shown = |path: &std::path::Path| path.display().to_string();
        Self {
            inside: [shown(&run.workspace), shown(&repo.path)],
            data: shown(&ctx.paths.data_dir),
        }
    }

    /// `text` with paths under the repository made relative, every other local
    /// path and every credential-shaped word replaced.
    pub(super) fn scrub(&self, text: &str) -> String {
        let mut text = without_private_keys(text);
        for root in &self.inside {
            assert!(root.starts_with('/'), "an absolute directory");
            text = text.replace(&format!("{root}/"), "");
        }
        assert!(self.data.starts_with('/'), "an absolute directory");
        text = text.replace(&self.data, PATH);
        let mut after_bearer = false;
        let words = text.split_inclusive(char::is_whitespace).map(|piece| {
            let word = piece.trim_end();
            let space = &piece[word.len()..];
            let kept = if after_bearer && !word.is_empty() {
                SECRET.to_owned()
            } else {
                scrubbed_word(word)
            };
            after_bearer = word.eq_ignore_ascii_case("bearer");
            format!("{kept}{space}")
        });
        words.collect()
    }
}

/// `text` with every PEM private key block replaced, to the end if unclosed.
fn without_private_keys(text: &str) -> String {
    const CLOSE: &str = "PRIVATE KEY-----";
    let mut kept = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("-----BEGIN ") {
        let (before, block) = rest.split_at(at);
        kept.push_str(before);
        let label = &block["-----BEGIN ".len()..];
        let Some(header) = label
            .find("-----")
            .filter(|at| label[..*at].ends_with("PRIVATE KEY"))
        else {
            kept.push_str("-----BEGIN ");
            rest = label;
            continue;
        };
        let body = &label[header + "-----".len()..];
        kept.push_str(SECRET);
        rest = body
            .find("-----END ")
            .and_then(|end| Some(&body[end + body[end..].find(CLOSE)? + CLOSE.len()..]))
            .unwrap_or_default();
    }
    assert!(rest.len() <= text.len(), "only what was read remains");
    kept.push_str(rest);
    assert!(!text.is_empty() || kept.is_empty(), "nothing is invented");
    kept
}

/// Whether `text` opens a JSON web token: `eyJ` and three base64url parts.
fn is_jwt(text: &str) -> bool {
    let token = text
        .split(|c: char| !c.is_ascii_alphanumeric() && !"-_.".contains(c))
        .next()
        .unwrap_or_default();
    let parts: Vec<&str> = token.split('.').collect();
    token.starts_with("eyJ") && parts.len() >= 3 && parts[..3].iter().all(|p| !p.is_empty())
}

/// `word` with URL credentials, then what follows the earliest secret or local
/// root, replaced.
fn scrubbed_word(word: &str) -> String {
    assert!(!word.contains(char::is_whitespace), "one word at a time");
    let word = match word.split_once("://") {
        Some((scheme, rest)) => match rest.split_once('@') {
            Some((_, host)) => format!("{scheme}://{SECRET}@{host}"),
            None => word.to_owned(),
        },
        None => word.to_owned(),
    };
    let starts = |at: usize| {
        word[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-')
    };
    let prefixed = SECRET_PREFIXES.iter().filter_map(|prefix| {
        let (at, _) = word.match_indices(prefix).find(|(at, _)| starts(*at))?;
        (word.len() - at >= prefix.len() + 8).then_some((at, SECRET))
    });
    let jwt = word
        .match_indices("eyJ")
        .find(|(at, _)| starts(*at) && is_jwt(&word[*at..]))
        .map(|(at, _)| (at, SECRET));
    let lower = word.to_ascii_lowercase();
    let keyed = SECRET_KEYS.iter().filter_map(|key| {
        let mut values = lower.match_indices(key).map(|(at, _)| at + key.len());
        let value = values.find(|v| *v < word.len() && !word[*v..].starts_with(SECRET))?;
        Some((value, SECRET))
    });
    let local = LOCAL_ROOTS.iter().filter_map(|root| {
        let (at, _) = word.match_indices(root).find(|(at, _)| starts(*at))?;
        Some((at, PATH))
    });
    match prefixed
        .chain(jwt)
        .chain(keyed)
        .chain(local)
        .min_by_key(|(at, _)| *at)
    {
        Some((at, replacement)) => {
            assert!(at < word.len(), "something is replaced");
            format!("{}{replacement}", &word[..at])
        }
        None => word,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_paths_and_credentials_are_replaced_and_repository_paths_kept() {
        let roots = Roots {
            inside: ["/w/tree".into(), "/w/repo".into()],
            data: "/w/data".into(),
        };
        let said = roots.scrub(
            "see /w/tree/src/a.rs and /home/someone/.env, token ghp_abcdefgh12345678\n\
             Bearer abc.def https://u:pw@host/x (/w/data/db) src/home/page.rs risk-free",
        );
        assert_eq!(
            said,
            "see src/a.rs and <local path> token [redacted]\n\
             Bearer [redacted] https://[redacted]@host/x (<local path>/db) src/home/page.rs risk-free"
        );
    }

    fn roots() -> Roots {
        Roots {
            inside: ["/w/tree".into(), "/w/repo".into()],
            data: "/w/data".into(),
        }
    }

    #[test]
    fn a_url_with_userinfo_still_has_its_other_credentials_replaced() {
        let said = roots().scrub("https://u:pw@host/x?k=ghp_abcdefgh12345678");
        assert_eq!(said, "https://[redacted]@host/x?k=[redacted]");
    }

    #[test]
    fn a_repeated_key_has_each_value_replaced() {
        let said = roots().scrub("https://token=a@host/x?token=opaque123");
        assert!(!said.contains("opaque123"), "{said}");
    }

    #[test]
    fn assigned_values_keys_and_tokens_are_replaced() {
        let said = roots().scrub(
            "PASSWORD=hunter2 access_token=abc ?api_key=zz eyJhbGc.eyJzdWI.c2ln\n\
             xoxb-123456789012 AIzaSyA1234567890 -----BEGIN CERTIFICATE-----\n\
             -----BEGIN RSA PRIVATE KEY-----\nMIIabc\n-----END RSA PRIVATE KEY----- after",
        );
        assert_eq!(
            said,
            "PASSWORD=[redacted] access_token=[redacted] ?api_key=[redacted] [redacted]\n\
             [redacted] [redacted] -----BEGIN CERTIFICATE-----\n[redacted] after"
        );
        let unclosed = roots().scrub("-----BEGIN PRIVATE KEY-----\nMIIabc");
        assert_eq!(unclosed, "[redacted]");
    }
}
