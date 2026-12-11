//! What never goes into an issue or a review note: any absolute local path and
//! credential-shaped words. The repository's own `gh` token is redacted before this.

use std::ops::Range;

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
/// The characters that continue a relative path such as `a.b/c-d+e_f/g`.
const PATH_CONTINUES: &str = "_-.+/";
/// The ASCII characters that end a URL inside a word, beside an unmatched closer.
const URL_ENDS: &str = "<>\"'`{}|\\^,;";
/// The characters that end a local path a word goes on after.
const PATH_ENDS: &str = ",;\"'`<>|)]}";
/// The URL schemes kept whole; any other `x://` may be a drive path such as `C://a`.
const URL_SCHEMES: [&str; 11] = [
    "http", "https", "ftp", "ftps", "sftp", "ssh", "git", "git+ssh", "ws", "wss", "s3",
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
        text = with_paths_under(&text, &self.data);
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

/// `text` with each path under `dir` replaced whole, to the next whitespace or delimiter.
fn with_paths_under(text: &str, dir: &str) -> String {
    assert!(!dir.is_empty(), "a directory to replace");
    let mut kept = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(dir) {
        kept.push_str(&rest[..at]);
        kept.push_str(PATH);
        let tail = &rest[at + dir.len()..];
        let end = tail.find(|c: char| c.is_whitespace() || PATH_ENDS.contains(c));
        rest = &tail[end.unwrap_or(tail.len())..];
    }
    kept.push_str(rest);
    assert!(!kept.contains(dir), "no path under the directory is left");
    kept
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

/// The earliest offset in `word` where an absolute local path starts, outside
/// a URL: `/a`, `//a`, `~/a`, `~user/a`, `C:\a`, `C:/a`, `\\host\a` or `file://`.
/// A drive path opens after any character, so `[INFO]C:\a` never slips through.
fn local_path_at(word: &str) -> Option<usize> {
    let urls = url_spans(word);
    let found = word.char_indices().map(|(at, _)| at).find(|&at| {
        let (before, rest) = word.split_at(at);
        let tag = before.ends_with('<') && is_closing_tag(rest);
        !urls.iter().any(|url| url.contains(&at))
            && !tag
            && (opens_path(before) || is_drive_path(rest))
            && is_local_path(rest)
    });
    assert!(found.is_none_or(|at| at < word.len()), "a path has a start");
    assert!(
        found.is_none_or(|at| urls.iter().all(|url| !url.contains(&at))),
        "a URL is never a local path"
    );
    found
}

/// Where each URL of `word` with one of [`URL_SCHEMES`] lies: from its scheme
/// to its end (see [`url_end`]).
fn url_spans(word: &str) -> Vec<Range<usize>> {
    let scheme_char = |c: &char| c.is_ascii_alphanumeric() || "+.-".contains(*c);
    let mut spans = Vec::new();
    for (separator, _) in word.match_indices("://") {
        let scheme_len = word[..separator]
            .chars()
            .rev()
            .take_while(scheme_char)
            .count();
        let start = separator - scheme_len;
        let scheme = &word[start..separator];
        if !URL_SCHEMES
            .iter()
            .any(|known| scheme.eq_ignore_ascii_case(known))
        {
            continue;
        }
        let end = url_end(word, separator + "://".len());
        assert!(
            start < end && end <= word.len(),
            "a URL is a part of its word"
        );
        spans.push(start..end);
    }
    spans
}

/// Where the URL whose body starts at `body` ends: at a non-ASCII character, one
/// of [`URL_ENDS`], or a `)` or `]` it never opened.
fn url_end(word: &str, body: usize) -> usize {
    assert!(
        word.is_char_boundary(body),
        "a URL body starts on a character"
    );
    let mut depth = 0_usize;
    for (offset, c) in word[body..].char_indices() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' if depth == 0 => return body + offset,
            ')' | ']' => depth -= 1,
            c if !c.is_ascii_graphic() || URL_ENDS.contains(c) => return body + offset,
            _ => {}
        }
    }
    word.len()
}

/// Whether `rest`, after a `<`, closes a markup tag such as `</div>`.
fn is_closing_tag(rest: &str) -> bool {
    let Some((name, _)) = rest.strip_prefix('/').and_then(|tag| tag.split_once('>')) else {
        return false;
    };
    name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Whether a path may start after `before`: anywhere but inside a relative path
/// (`src/a`, `../a`, `c++/a`, `app/[id]/a`), emphasis aside, or after a flag (`-I/a`).
fn opens_path(before: &str) -> bool {
    let flag = (before.trim_start_matches(['-', '+']).chars()).all(|c| c.is_ascii_alphabetic())
        && before.starts_with(['-', '+']);
    let unemphasized = before.trim_end_matches(['*', '_', '~']);
    let Some(last) = unemphasized.chars().next_back() else {
        return true;
    };
    let ellipsis = unemphasized.ends_with("...");
    let continues = last.is_alphanumeric()
        || (PATH_CONTINUES.contains(last) && !ellipsis)
        || closes_path_group(unemphasized);
    flag || !continues
}

/// Whether `before` ends with a `)`, `]` or `}` whose opener follows a `/`, as
/// in `app/(auth)`; not a log prefix `[x]`, `rustc[1/4]` or `[d](url)`.
fn closes_path_group(before: &str) -> bool {
    if !before.ends_with([')', ']', '}']) {
        return false;
    }
    let mut depth = 0_usize;
    for (at, c) in before.char_indices().rev() {
        match c {
            ')' | ']' | '}' => depth += 1,
            '(' | '[' | '{' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            let prior = before[..at].chars().next_back();
            return prior == Some('/');
        }
    }
    false
}

/// Whether `rest` starts with a drive path such as `C:\a` or `C:/a`.
fn is_drive_path(rest: &str) -> bool {
    let mut chars = rest.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.next() == Some(':')
        && chars.next().is_some_and(|c| c == '\\' || c == '/')
}

/// Whether `rest` starts with an absolute local path.
fn is_local_path(rest: &str) -> bool {
    let first = rest.chars().next();
    let drive = is_drive_path(rest);
    let home = rest
        .strip_prefix('~')
        .and_then(|user| user.split_once('/'))
        .is_some_and(|(user, _)| {
            user.chars()
                .all(|c| c.is_alphanumeric() || "_.-".contains(c))
                && !user.starts_with(|c: char| c.is_ascii_digit())
        });
    let names = |c: Option<char>| c.is_some_and(|c| !"/\\*<>)]}\"'`,;:|".contains(c));
    let unc = rest.starts_with("\\\\") && names(rest.chars().nth(2));
    let rooted = first == Some('/') && names(rest.trim_start_matches('/').chars().next());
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
             Bearer [redacted] https://[redacted]@host/x (<local path>) src/home/page.rs risk-free"
        );
    }

    fn roots() -> Roots {
        Roots {
            inside: ["/w/tree".into(), "/w/repo".into()],
            data: "/w/data".into(),
        }
    }

    #[test]
    fn any_absolute_local_path_is_replaced_and_relative_paths_and_urls_kept() {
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
            ("host:/srv2/data", "hos<local path>"),
            ("file:///Volumes/x", "<local path>"),
            ("/w/tree", "<local path>"),
            ("</private/build/input.txt>", "<<local path>"),
            ("realpath>/private/build/f", "realpath><local path>"),
            ("<path>/private/var/f</path>", "<path><local path>"),
            ("-I/private/var/include", "-I<local path>"),
            ("//private/var/folders/ab/f", "<local path>"),
            ("_/opt2/secret_", "_<local path>"),
            ("**/opt/secret**", "**<local path>"),
            ("(/w/data/db/x)", "(<local path>)"),
            ("/w/tree/app/[id]/page.tsx", "app/[id]/page.tsx"),
            ("@/private/build/compiler.rsp", "@<local path>"),
            ("f=@/private/var/f", "f=@<local path>"),
            (
                "\u{201c}/private/build/input.txt\u{201d}",
                "\u{201c}<local path>",
            ),
            ("\u{2018}/private/var/f.c\u{2019}:", "\u{2018}<local path>"),
            (
                "\u{2014}/private/etc/x \u{2192}/private/f",
                "\u{2014}<local path> \u{2192}<local path>",
            ),
            (
                "!/p/f #/p/f $/p/f &/p/f ?/p/f",
                "!<local path> #<local path> $<local path> &<local path> ?<local path>",
            ),
            ("D://build/out.log", "<local path>"),
            (".../private/x", "...<local path>"),
            ("\"\\/private\\/var\\/f\"", "\"\\<local path>"),
            ("/[staging]/credentials.pem", "<local path>"),
            ("/(staging)/credentials.pem", "<local path>"),
            (
                "[d](https://a.com)/private/f",
                "[d](https://a.com)<local path>",
            ),
            ("https://a.com,/private/var/f", "https://a.com,<local path>"),
            (
                "url=https://a.com;dir=/private/var/f",
                "url=https://a.com;dir=<local path>",
            ),
            (
                "(/w/data/db),https://example.com/docs/start",
                "(<local path>),https://example.com/docs/start",
            ),
            ("[INFO]C:\\build\\compiler.log", "[INFO]<local path>"),
            (
                "[1/4]D:\\ci\\checkout\\src\\main.rs:22",
                "[1/4]<local path>",
            ),
            ("[x]/private/var/y", "[x]<local path>"),
            ("build1C:/ci/x", "build1<local path>"),
            ("(a+b)/2", "(a+b)<local path>"),
            ("f(x)/2", "f(x)<local path>"),
            ("rustc[1/4]/private/var/y", "rustc[1/4]<local path>"),
            (
                "[INFO]buildC://ci/checkout/src/main.rs:22",
                "[INFO]build<local path>",
            ),
        ] {
            assert_eq!(roots().scrub(text), shown, "{text}");
        }
        for text in [
            "crates/x/y.rs:12 ./src/a.rs:1 ../b/c.rs",
            "app/[id]/page.tsx:3 app/(auth)/login/page.tsx pages/{locale}/index.js",
            "src/**/mod.rs crates/c++/src/lib.rs:12",
            "https://github.com/o/r/blob/main/app/(auth)/page.tsx#L3",
            "https://example.com/#/settings https://host/login?next=/dashboard",
            "http://localhost:8080/api https://[::1]/guides/start",
            "and/or I/O N/A 50/50 ~5/10 </div> /* note */ // why (/)",
            "[docs](https://example.com/a_(b)/c) https://de.wikipedia.org/wiki/Stra\u{df}e/x",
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
