//! What never goes into an issue: local paths and credential-shaped words.
//! The repository's own `gh` token is redacted before this.

use archon_core::repo::Repo;
use archon_core::run::PipelineRun;

use crate::context::DaemonContext;

const SECRET_PREFIXES: [&str; 8] = [
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "sk-",
    "AKIA",
];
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
        let mut text = text.to_owned();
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

/// `word` with what follows a secret prefix, URL credentials or a local root
/// replaced.
fn scrubbed_word(word: &str) -> String {
    assert!(!word.contains(char::is_whitespace), "one word at a time");
    if let Some((scheme, rest)) = word.split_once("://")
        && let Some((_, host)) = rest.split_once('@')
    {
        return format!("{scheme}://{SECRET}@{host}");
    }
    let starts = |at: usize| {
        word[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-')
    };
    let secret = SECRET_PREFIXES.iter().find_map(|prefix| {
        let (at, _) = word.match_indices(prefix).find(|(at, _)| starts(*at))?;
        (word.len() - at >= prefix.len() + 8).then_some((at, SECRET))
    });
    let local = LOCAL_ROOTS.iter().find_map(|root| {
        let (at, _) = word.match_indices(root).find(|(at, _)| starts(*at))?;
        Some((at, PATH))
    });
    match secret.or(local) {
        Some((at, replacement)) => format!("{}{replacement}", &word[..at]),
        None => word.to_owned(),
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
}
