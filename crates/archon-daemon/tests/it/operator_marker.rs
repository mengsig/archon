//! Aether labels every message on Archon's socket an authenticated operator
//! instruction. Only the operator's own words may go that way; everything
//! archond says to an agent goes as its note (`send_note`), a trigger.

use std::path::{Path, PathBuf};

/// Every `send_message` call archond may make, and the operator's words it relays.
const RELAYS: &[(&str, &str)] = &[
    ("supervisor.rs", "the operator's chat to the orchestrator"),
    (
        "executor/steer/owed.rs",
        "a steer note the operator wrote, live or parked, labelled as relayed",
    ),
    (
        "design/delivery.rs",
        "a design note quoting the operator's words, with its picture",
    ),
];

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).expect("the daemon's sources are readable");
    for entry in entries {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

/// The calls of `send_message` in `text`, skipping definitions and comments.
fn message_calls(text: &str) -> usize {
    text.lines()
        .map(str::trim_start)
        .filter(|line| !line.starts_with("//") && !line.contains("fn send_message"))
        .filter(|line| {
            line.contains("send_message(") || line.contains("send_message_with_attachments(")
        })
        .count()
}

/// Grep, not a list kept by hand: a new `send_message` call anywhere in
/// archond fails here until it is one of the operator's relays above.
#[test]
fn only_the_operators_words_go_as_a_message_labelled_theirs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&root, &mut files);
    assert!(
        files.len() > 50,
        "the walk found the daemon: {}",
        files.len()
    );
    let mut sending: Vec<(String, usize)> = files
        .iter()
        .filter_map(|path| {
            let text = std::fs::read_to_string(path).expect("a source file");
            let calls = message_calls(&text);
            let name = path.strip_prefix(&root).expect("under src");
            (calls > 0).then(|| (name.to_string_lossy().replace('\\', "/"), calls))
        })
        .collect();
    sending.sort();
    let mut allowed: Vec<(String, usize)> = RELAYS
        .iter()
        .map(|(file, _)| ((*file).to_owned(), 1))
        .collect();
    allowed.sort();
    assert_eq!(
        sending, allowed,
        "a daemon message to an agent must go as `send_note` unless it relays the operator's words"
    );
}
