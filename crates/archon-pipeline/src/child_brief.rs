//! The note Archon sends every child delegated beneath a stage's lead: the
//! item's request verbatim, the documents it names and, for a reviewer, the
//! order to check each requirement. A lead's own brief to a child is its
//! paraphrase; requirements it drops would otherwise reach no child at all.

use std::collections::HashSet;

/// Most bytes of the request a note carries; the rest is named, not sent.
pub const CHILD_BRIEF_LIMIT: usize = 16 * 1024;

/// Most bytes a whole note takes: the request, its document list and the rest.
pub const CHILD_NOTE_LIMIT: usize = CHILD_BRIEF_LIMIT + 6 * 1024;

/// Most documents a note lists, most bytes one may take, and all of them may.
const MAX_NAMED_DOCUMENTS: usize = 50;
const MAX_DOCUMENT_BYTES: usize = 300;
const MAX_DOCUMENTS_BYTES: usize = 4 * 1024;

/// The lines that delimit the verbatim request.
pub const BRIEF_BEGIN: &str = "<<<ARCHON ITEM REQUEST: BEGIN>>>";
pub const BRIEF_END: &str = "<<<ARCHON ITEM REQUEST: END>>>";

/// What a reviewer child is told, with the request or alone when it holds it.
pub const REVIEWER_ORDER: &str = "As a reviewer: check each requirement the request states \
    against the change, and report every one the change misses as a finding that cites it.";

/// Extensions of a file a request names as a document to read.
const DOCUMENT_EXTENSIONS: &[&str] = &[
    "adoc", "c", "cc", "cpp", "csv", "docx", "gif", "go", "h", "hpp", "htm", "html", "ipynb",
    "java", "jpeg", "jpg", "js", "json", "jsonl", "jsx", "kt", "markdown", "md", "mdx", "org",
    "pdf", "png", "pptx", "proto", "py", "rs", "rst", "sh", "sql", "svg", "toml", "ts", "tsv",
    "tsx", "txt", "webp", "xlsx", "xml", "yaml", "yml",
];

/// Files a request names without an extension, matched on the file name.
const EXTENSIONLESS_DOCUMENTS: &[&str] = &[
    "AGENTS",
    "CHANGELOG",
    "CLAUDE",
    "CONTRIBUTING",
    "Dockerfile",
    "Justfile",
    "LICENSE",
    "Makefile",
    "README",
    "SECURITY",
];

/// Archon's note to a child of item `item`'s stage, whose request is `brief`:
/// the request verbatim up to [`CHILD_BRIEF_LIMIT`] bytes, then where it is whole.
pub fn child_brief_note(item: &str, brief: &str, reviewer: bool) -> String {
    assert!(!item.trim().is_empty(), "a request belongs to an item");
    assert!(!brief.trim().is_empty(), "an empty request is not sent");
    let whole = format!("`archon queue show {item}` prints it whole, at the end of its output");
    let shown = &brief[..floor_char_boundary(brief, CHILD_BRIEF_LIMIT)];
    let cut = match shown.len() < brief.len() {
        true => format!(
            "\nThe request is cut here, at {} of its {} bytes: {whole}.\n",
            shown.len(),
            brief.len()
        ),
        false => String::new(),
    };
    let documents = documents_section(brief, &whole);
    let review = match reviewer {
        true => format!("\n{REVIEWER_ORDER}\n"),
        false => String::new(),
    };
    let note = format!(
        "Archon: the original request of item {item}, verbatim. Your parent's brief is its \
         summary; the request's explicit constraints (process, scope, \"no sub-agents\", \
         file or tool limits) bind your part of the work too. Ask your parent where the two \
         conflict.\n\n{BRIEF_BEGIN}\n{shown}\n{BRIEF_END}\n{cut}\n{documents}{review}"
    );
    assert!(note.len() <= CHILD_NOTE_LIMIT, "the note stays bounded");
    note
}

/// Archon's note to a reviewer child that already holds item `item`'s request.
pub fn reviewer_order_note(item: &str) -> String {
    assert!(!item.trim().is_empty(), "a request belongs to an item");
    let note = format!("Archon: your brief holds item {item}'s original request. {REVIEWER_ORDER}");
    debug_assert!(note.contains(REVIEWER_ORDER));
    note
}

/// The list of what `brief` names, bounded in count and bytes; anything left
/// out is counted, with where to read the request `whole`.
fn documents_section(brief: &str, whole: &str) -> String {
    let named = named_documents(brief);
    if named.is_empty() {
        return "Archon found no document paths or links in the request.\n".to_owned();
    }
    let mut listed = Vec::new();
    let mut bytes = 0;
    for document in &named {
        let fits = document.len() <= MAX_DOCUMENT_BYTES
            && bytes + document.len() <= MAX_DOCUMENTS_BYTES
            && listed.len() < MAX_NAMED_DOCUMENTS;
        if fits {
            bytes += document.len();
            listed.push(format!("- `{document}`"));
        }
    }
    let omitted = named.len() - listed.len();
    let more = match omitted {
        0 => String::new(),
        n => format!("\n{n} more it names are not listed here: {whole}."),
    };
    assert!(bytes <= MAX_DOCUMENTS_BYTES, "the list stays bounded");
    format!(
        "Documents the request names; read those that bear on your part:\n{}{more}\n",
        listed.join("\n")
    )
}

/// The files and links `brief` names, in order, once each: a URL, a path with a
/// document's extension, a well-known or upper-case file name, or a code span's path.
pub fn named_documents(brief: &str) -> Vec<&str> {
    let mut found: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut consider = |token, code| {
        if let Some(document) = as_document(token, code)
            && seen.insert(document)
        {
            found.push(document);
        }
    };
    let separators = |c: char| c.is_whitespace() || "()[]<>\"',|".contains(c);
    // Between backticks are the odd segments: code spans, whose paths need no extension.
    for (at, segment) in brief.split('`').enumerate() {
        let code = at % 2 == 1 && !segment.contains(char::is_whitespace);
        segment
            .split(separators)
            .for_each(|token| consider(token, code));
    }
    debug_assert_eq!(found.len(), seen.len(), "each document once");
    assert!(found.iter().all(|d| !d.is_empty()));
    found
}

/// `token` as a document: trimmed of punctuation and of a `:line` suffix. A
/// `code` span's path needs no extension; in prose, "and/or" is not one.
fn as_document(token: &str, code: bool) -> Option<&str> {
    let token = token
        .trim_start_matches('*')
        .trim_end_matches(['.', ':', ';', '!', '?', '*']);
    if token.starts_with("https://") || token.starts_with("http://") {
        return (token.len() > "https://".len()).then_some(token);
    }
    let path = strip_line_suffix(token);
    if path.contains("://") || path.is_empty() {
        return None;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.is_empty() {
        return None;
    }
    let documented = match name.rsplit_once('.') {
        Some((stem, extension)) => {
            !stem.is_empty()
                && DOCUMENT_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        }
        None => EXTENSIONLESS_DOCUMENTS.contains(&name) || is_upper_case_document(path, name),
    };
    let code_path = code && path.contains('/') && path.chars().all(is_path_char);
    (documented || code_path).then_some(path)
}

/// A path like `docs/SPEC`: an upper-case file name, as documents are named,
/// in a directory with a lower-case name, unlike "TCP/IP".
fn is_upper_case_document(path: &str, name: &str) -> bool {
    debug_assert!(path.ends_with(name), "the name ends its path");
    let Some(directory) = path.strip_suffix(name).and_then(|d| d.strip_suffix('/')) else {
        return false;
    };
    let upper = name.chars().filter(char::is_ascii_uppercase).count() >= 2
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || "_-".contains(c));
    upper && directory.chars().any(|c| c.is_ascii_lowercase()) && path.chars().all(is_path_char)
}

fn is_path_char(c: char) -> bool {
    c.is_alphanumeric() || "/._-~".contains(c)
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
/// whole request `brief`, word for word up to whitespace.
pub fn holds_brief(text: &str, brief: &str) -> bool {
    let brief = collapse_whitespace(brief);
    assert!(!brief.is_empty(), "an empty request is never sent");
    let text = collapse_whitespace(text);
    text.contains(&brief)
}

/// Whether `text` already tells its reviewer [`REVIEWER_ORDER`].
pub fn holds_reviewer_order(text: &str) -> bool {
    collapse_whitespace(text).contains(&collapse_whitespace(REVIEWER_ORDER))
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

    fn block_of(note: &str) -> &str {
        let start = note.find(BRIEF_BEGIN).unwrap() + BRIEF_BEGIN.len() + 1;
        let end = note.find(BRIEF_END).unwrap() - 1;
        &note[start..end]
    }

    #[test]
    fn a_short_request_is_sent_whole_between_its_delimiters() {
        let brief = "Fix the parser.\nDo not use sub-agents. See `docs/SPEC.md`.";
        let note = child_brief_note("qi_1", brief, false);
        let block = format!("{BRIEF_BEGIN}\n{brief}\n{BRIEF_END}");
        assert!(note.contains(&block), "{note}");
        assert!(!note.contains("cut here"), "{note}");
        assert!(note.contains("- `docs/SPEC.md`"), "{note}");
        assert!(
            !note.contains(REVIEWER_ORDER),
            "a worker is not told to review"
        );
    }

    #[test]
    fn the_request_keeps_its_leading_and_trailing_whitespace() {
        let brief = "\n  Fix the parser.\n\n";
        assert_eq!(block_of(&child_brief_note("qi_1", brief, false)), brief);
    }

    #[test]
    fn a_reviewer_is_told_to_check_every_requirement() {
        let note = child_brief_note("qi_1", "Ship the thing.", true);
        assert!(note.contains(REVIEWER_ORDER), "{note}");
        assert!(note.contains("found no document paths or links"), "{note}");
        let alone = reviewer_order_note("qi_1");
        assert!(holds_reviewer_order(&alone) && !alone.contains(BRIEF_BEGIN));
    }

    #[test]
    fn a_long_request_is_cut_at_the_limit_and_says_where_it_is_whole() {
        // A multi-byte character straddles the limit: the cut never splits it.
        let brief = format!("{}é{}", "a".repeat(CHILD_BRIEF_LIMIT - 1), "b".repeat(5000));
        let note = child_brief_note("qi_long", &brief, false);
        let shown = block_of(&note);
        assert_eq!(shown.len(), CHILD_BRIEF_LIMIT - 1, "cut before the é");
        assert!(brief.starts_with(shown), "the part sent is verbatim");
        assert!(note.contains("`archon queue show qi_long`"), "{note:.200}");
        assert!(note.contains(&format!("of its {} bytes", brief.len())));
        assert!(note.len() <= CHILD_NOTE_LIMIT);
    }

    #[test]
    fn long_or_many_documents_keep_the_note_bounded_and_are_counted() {
        let long_url = format!("https://x.io/{}", "p".repeat(100_000));
        let paths: Vec<String> = (0..200).map(|n| format!("docs/{n:0>150}.md")).collect();
        let brief = format!("Read {long_url} and {}.", paths.join(" "));
        let note = child_brief_note("qi_docs", &brief, true);
        assert!(note.len() <= CHILD_NOTE_LIMIT, "{} bytes", note.len());
        assert!(!note.contains(&long_url), "an overlong entry is not listed");
        assert!(
            note.contains(&format!("- `{}`", paths[0])),
            "the first paths are listed"
        );
        let listed = note.matches("\n- `docs/").count();
        let omitted = 201 - listed;
        assert!(note.contains(&format!("{omitted} more it names are not listed here")));
        assert!(
            note.contains(REVIEWER_ORDER),
            "the order survives the bound"
        );
    }

    #[test]
    fn a_request_naming_many_distinct_documents_is_scanned_in_linear_time() {
        // Quadratic deduplication would take billions of comparisons here.
        let brief: String = (0..60_000).map(|n| format!("d/{n}.md d/{n}.md ")).collect();
        let named = named_documents(&brief);
        assert_eq!(named.len(), 60_000, "each distinct path once");
        assert_eq!(
            (named[0], named[59_999]),
            ("d/0.md", "d/59999.md"),
            "in order"
        );
        let note = child_brief_note("qi_many", &brief, false);
        assert!(note.len() <= CHILD_NOTE_LIMIT);
        let listed = note.matches("\n- `d/").count();
        assert!(
            note.contains(&format!("{} more it names", 60_000 - listed)),
            "{listed}"
        );
    }

    #[test]
    fn documents_are_paths_and_links_once_each_in_order() {
        let brief = "Pointers: `pipelines/adaptive/build.md` lines ~24, \
            crates/archon-pipeline/src/contract.rs:285-291, see [spec](https://x.io/spec), \
            the `docs/SPEC` page, the Makefile and `Dockerfile`. Again \
            pipelines/adaptive/build.md. Not these: e.g. v1.2.6, `bench/`, and/or, make lint.";
        assert_eq!(
            named_documents(brief),
            [
                "pipelines/adaptive/build.md",
                "crates/archon-pipeline/src/contract.rs",
                "https://x.io/spec",
                "docs/SPEC",
                "Makefile",
                "Dockerfile",
            ]
        );
    }

    #[test]
    fn prose_paths_without_an_extension_and_listed_code_spans_are_documents() {
        let brief = "Read docs/SPEC and design/API-V2, then `docs/a.md,docs/b.md` and \
            `src/bin/tool`. Not TCP/IP, input/output, SPEC or `make lint`.";
        assert_eq!(
            named_documents(brief),
            [
                "docs/SPEC",
                "design/API-V2",
                "docs/a.md",
                "docs/b.md",
                "src/bin/tool"
            ]
        );
    }

    #[test]
    fn a_document_named_past_the_cut_is_still_listed() {
        let brief = format!("{} Read docs/LATE.", "a ".repeat(CHILD_BRIEF_LIMIT));
        let note = child_brief_note("qi_late", &brief, false);
        assert!(
            !block_of(&note).contains("docs/LATE"),
            "it lies past the cut"
        );
        assert!(
            note.contains("- `docs/LATE`"),
            "{}",
            &note[note.len() - 400..]
        );
    }

    #[test]
    fn a_child_holds_the_request_only_when_it_carries_all_of_it() {
        let brief = "Fix the parser.\n\nKeep the  diff focused.";
        assert!(holds_brief(
            "Context:\nFix the parser. Keep the diff\nfocused. Go.",
            brief
        ));
        assert!(
            !holds_brief("Fix the parser.", brief),
            "a part is not the whole"
        );
        let other = child_brief_note("qi_other", "Another request.", false);
        assert!(
            !holds_brief(&other, brief),
            "another item's block is not this one"
        );
        let open = format!("{BRIEF_BEGIN}\nFix the parser.");
        assert!(
            !holds_brief(&open, brief),
            "an incomplete block is not the request"
        );
    }
}
