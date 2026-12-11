//! What never goes into an issue or a review note: local paths and credential-shaped words.
//! Any absolute path outside the repository is a local path, under a known root or not.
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

/// The earliest offset in `word` where an absolute local path starts, wherever
/// it points: `/a`, `~/a`, `~user/a`, `C:\a`, `C:/a`, `\\host\a` or a `file://` URL.
fn local_path_at(word: &str) -> Option<usize> {
    let found = word.char_indices().map(|(at, _)| at).find(|&at| {
        let before = &word[..at];
        opens_path(before) && is_local_path(&word[at..])
    });
    assert!(found.is_none_or(|at| at < word.len()), "a path has a start");
    assert!(
        found.is_none_or(|at| word.is_char_boundary(at)),
        "a path starts on a character"
    );
    found
}

/// Whether a path may start after `before`: not inside a word, a relative path
/// (`./a`, `src/a`), a closing tag (`</a>`), or the tail of a redacted path.
fn opens_path(before: &str) -> bool {
    let (_, marker_end) = PATH.rsplit_once(' ').expect("the marker is two words");
    if before.ends_with(marker_end) {
        return false;
    }
    before
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_alphanumeric() && !"_-./\\<".contains(c))
}

/// Whether `rest` starts with an absolute local path.
fn is_local_path(rest: &str) -> bool {
    let segment =
        |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || "_.-~@+%$".contains(c));
    let mut chars = rest.chars();
    let (first, second) = (chars.next(), chars.next());
    let drive = first.is_some_and(|c| c.is_ascii_alphabetic())
        && second == Some(':')
        && chars.next().is_some_and(|c| c == '\\' || c == '/');
    let home = rest
        .strip_prefix('~')
        .and_then(|user| user.split_once('/'))
        .is_some_and(|(user, _)| {
            user.chars()
                .all(|c| c.is_alphanumeric() || "_.-".contains(c))
                && !user.starts_with(|c: char| c.is_ascii_digit())
        });
    let unc = rest.starts_with("\\\\") && segment(rest.chars().nth(2));
    let rooted = first == Some('/') && segment(second);
    let file_url = rest
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file://"));
    drive || home || unc || rooted || file_url
}

/// `word` with URL credentials, then what follows the earliest secret or local
/// path, replaced.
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
    let local = local.chain(local_path_at(&word).map(|at| (at, PATH)));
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
    fn any_absolute_local_path_is_replaced_outside_the_known_roots() {
        for (text, shown) in [
            ("/private/var/folders/ab/xyz/T/f.txt", "<local path>"),
            ("at /opt/secret/x:3", "at <local path>"),
            ("(~/foo)", "(<local path>"),
            ("~someone/.ssh/id", "<local path>"),
            ("C:\\Users\\op\\key.pem", "<local path>"),
            ("see D:/build/out.log", "see <local path>"),
            ("\\\\server\\share\\f", "<local path>"),
            ("`/etc/passwd`", "`<local path>"),
            ("PATH=/usr/local/bin", "PATH=<local path>"),
            ("host:/srv2/data", "host:<local path>"),
            ("file:///Volumes/x", "<local path>"),
            ("/w/tree", "<local path>"),
        ] {
            assert_eq!(roots().scrub(text), shown, "{text}");
        }
    }

    #[test]
    fn repository_paths_urls_and_prose_slashes_are_kept() {
        for text in [
            "crates/x/y.rs:12",
            "./src/a.rs:1 ../b/c.rs",
            "https://github.com/o/r/blob/main/src/a.rs#L3",
            "http://localhost:8080/api",
            "and/or I/O N/A 50/50 ~5/10 </div> /* note */ // why",
            "(<local path>/db)",
        ] {
            assert_eq!(roots().scrub(text), text, "{text}");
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
