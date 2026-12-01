//! The note Archon sends every child delegated beneath a stage's lead: the
//! item's request verbatim, the documents it names and, for a reviewer, the
//! order to check each requirement. A lead's own brief to a child is its
//! paraphrase; requirements it drops would otherwise reach no child at all.

/// Most bytes of the request a note carries; the rest is named, not sent.
pub const CHILD_BRIEF_LIMIT: usize = 16 * 1024;

/// Most documents a note lists.
const MAX_NAMED_DOCUMENTS: usize = 50;

/// The lines that delimit the verbatim request.
pub const BRIEF_BEGIN: &str = "<<<ARCHON ITEM REQUEST: BEGIN>>>";
pub const BRIEF_END: &str = "<<<ARCHON ITEM REQUEST: END>>>";

/// Extensions of a file a request names as a document to read.
const DOCUMENT_EXTENSIONS: &[&str] = &[
    "adoc", "c", "cc", "cpp", "csv", "docx", "gif", "go", "h", "hpp", "htm", "html", "ipynb",
    "java", "jpeg", "jpg", "js", "json", "jsonl", "jsx", "kt", "markdown", "md", "mdx", "org",
    "pdf", "png", "pptx", "proto", "py", "rs", "rst", "sh", "sql", "svg", "toml", "ts", "tsv",
    "tsx", "txt", "webp", "xlsx", "xml", "yaml", "yml",
];

/// Archon's note to a child of item `item`'s stage, whose request is `brief`:
/// the request up to [`CHILD_BRIEF_LIMIT`] bytes, then where it is whole.
pub fn child_brief_note(item: &str, brief: &str, reviewer: bool) -> String {
    let brief = brief.trim();
    assert!(!item.trim().is_empty(), "a request belongs to an item");
    assert!(!brief.is_empty(), "an empty request is not sent");
    let shown = &brief[..floor_char_boundary(brief, CHILD_BRIEF_LIMIT)];
    let cut = match shown.len() < brief.len() {
        true => format!(
            "\nThe request is cut here, at {} of its {} bytes: `archon queue show {item}` \
             prints it whole, at the end of its output.\n",
            shown.len(),
            brief.len()
        ),
        false => String::new(),
    };
    let documents = documents_line(&named_documents(brief));
    let review = match reviewer {
        true => {
            "\nAs a reviewer: check each requirement the request states against the \
                 change, and report every one the change misses as a finding that cites it.\n"
        }
        false => "",
    };
    let note = format!(
        "Archon: the original request of item {item}, verbatim. Your parent's brief is its \
         summary; the request's explicit constraints (process, scope, \"no sub-agents\", \
         file or tool limits) bind your part of the work too. Ask your parent where the two \
         conflict.\n\n{BRIEF_BEGIN}\n{shown}\n{BRIEF_END}\n{cut}\n{documents}{review}"
    );
    debug_assert!(note.contains(BRIEF_END), "the block is always closed");
    note
}

fn documents_line(documents: &[String]) -> String {
    if documents.is_empty() {
        return "The request names no documents.\n".to_owned();
    }
    let listed: Vec<String> = documents.iter().map(|doc| format!("- `{doc}`")).collect();
    format!(
        "Documents the request names; read those that bear on your part:\n{}\n",
        listed.join("\n")
    )
}

/// The files and links `brief` names, in order, once each, at most
/// `MAX_NAMED_DOCUMENTS`: a URL, or a path whose extension a document has.
pub fn named_documents(brief: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let separators = |c: char| c.is_whitespace() || "()[]<>\"'`,|".contains(c);
    for token in brief.split(separators) {
        let Some(document) = as_document(token) else {
            continue;
        };
        if found.contains(&document) {
            continue;
        }
        found.push(document);
        if found.len() == MAX_NAMED_DOCUMENTS {
            break;
        }
    }
    assert!(found.len() <= MAX_NAMED_DOCUMENTS);
    found
}

/// `token` as a document: trimmed of punctuation and of a `:line` suffix.
fn as_document(token: &str) -> Option<String> {
    let token = token
        .trim_start_matches('*')
        .trim_end_matches(['.', ':', ';', '!', '?', '*']);
    if token.starts_with("https://") || token.starts_with("http://") {
        return (token.len() > "https://".len()).then(|| token.to_owned());
    }
    let path = strip_line_suffix(token);
    if path.contains("://") {
        return None;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let (stem, extension) = name.rsplit_once('.')?;
    let known = DOCUMENT_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str());
    (known && !stem.is_empty()).then(|| path.to_owned())
}

/// `path` without a trailing `:12` or `:12-30`.
fn strip_line_suffix(path: &str) -> &str {
    match path.rsplit_once(':') {
        Some((head, lines))
            if !lines.is_empty() && lines.chars().all(|c| c.is_ascii_digit() || c == '-') =>
        {
            head
        }
        _ => path,
    }
}

/// Whether `text` (a child's objective or instructions) already carries the
/// request `brief`, word for word up to whitespace, or Archon's block of it.
pub fn holds_brief(text: &str, brief: &str) -> bool {
    let brief = collapse_whitespace(brief);
    assert!(!brief.is_empty(), "an empty request is never sent");
    if text.contains(BRIEF_BEGIN) {
        return true;
    }
    collapse_whitespace(text).contains(&brief)
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The largest index at most `limit` that starts a character of `text`.
fn floor_char_boundary(text: &str, limit: usize) -> usize {
    if limit >= text.len() {
        return text.len();
    }
    let mut at = limit;
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_request_is_sent_whole_between_its_delimiters() {
        let brief = "Fix the parser.\nDo not use sub-agents. See `docs/SPEC.md`.";
        let note = child_brief_note("qi_1", brief, false);
        let block = format!("{BRIEF_BEGIN}\n{brief}\n{BRIEF_END}");
        assert!(note.contains(&block), "{note}");
        assert!(!note.contains("cut here"), "{note}");
        assert!(note.contains("- `docs/SPEC.md`"), "{note}");
        assert!(
            !note.contains("As a reviewer"),
            "a worker is not told to review"
        );
    }

    #[test]
    fn a_reviewer_is_told_to_check_every_requirement() {
        let note = child_brief_note("qi_1", "Ship the thing.", true);
        assert!(
            note.contains("check each requirement the request states"),
            "{note}"
        );
        assert!(note.contains("The request names no documents."), "{note}");
    }

    #[test]
    fn a_long_request_is_cut_at_the_limit_and_says_where_it_is_whole() {
        // A multi-byte character straddles the limit: the cut never splits it.
        let brief = format!("{}é{}", "a".repeat(CHILD_BRIEF_LIMIT - 1), "b".repeat(5000));
        let note = child_brief_note("qi_long", &brief, false);
        let start = note.find(BRIEF_BEGIN).unwrap() + BRIEF_BEGIN.len() + 1;
        let end = note.find(BRIEF_END).unwrap() - 1;
        let shown = &note[start..end];
        assert_eq!(shown.len(), CHILD_BRIEF_LIMIT - 1, "cut before the é");
        assert!(brief.starts_with(shown), "the part sent is verbatim");
        assert!(
            note.contains("`archon queue show qi_long`"),
            "{}",
            &note[end..]
        );
        assert!(note.contains(&format!("of its {} bytes", brief.len())));
        assert!(
            note.len() < CHILD_BRIEF_LIMIT + 2048,
            "the note stays bounded"
        );
    }

    #[test]
    fn documents_are_paths_and_links_once_each_in_order() {
        let brief = "Pointers: `pipelines/adaptive/build.md` lines ~24, \
            crates/archon-pipeline/src/contract.rs:285-291, see [spec](https://x.io/spec). \
            Again pipelines/adaptive/build.md. Not these: e.g. v1.2.6, `bench/`, make lint.";
        assert_eq!(
            named_documents(brief),
            [
                "pipelines/adaptive/build.md",
                "crates/archon-pipeline/src/contract.rs",
                "https://x.io/spec",
            ]
        );
    }

    #[test]
    fn a_child_holds_the_request_when_it_carries_it_or_archon_s_block() {
        let brief = "Fix the parser.\n\nKeep the  diff focused.";
        assert!(holds_brief(
            "Context:\nFix the parser. Keep the diff\nfocused. Go.",
            brief
        ));
        assert!(holds_brief(&format!("fwd: {BRIEF_BEGIN} …"), brief));
        assert!(
            !holds_brief("Fix the parser.", brief),
            "a part is not the whole"
        );
    }
}
