//! Parsing chat input lines: plain text goes to the orchestrator, `/…`
//! lines are slash commands (ARCHITECTURE §12). Pure.

use std::fmt::Write as _;

use archon_core::id::QueueItemId;
use archon_core::operator_commands::OPERATOR_COMMANDS;
use archon_core::protocol::{PauseTarget, RepoRef};

/// What `/progress` says now that the chat shows only the conversation.
pub const PROGRESS_MOVED: &str =
    "the chat shows the conversation as Aether's /focus does; `archon log` shows progress";

/// The chat's own commands, after the operator commands every surface takes.
const CHAT_HELP: &str = "\
  /archon answer|approve|reject|merge   the same as /answer, /approve, /reject, /merge
  /archon undo N          undo operator change N from the Authority feed
  /archon reset [--repo NAME]   forget the saved settings of a scope
  /diff <id>              show the branch a local-ship item left, before /merge
  /image <path>           attach an image file to the next message
  /help                   this list
  /quit                   leave (also Ctrl-D, or Ctrl-C twice)
Start a line with // to send literal slash text; the escape stays in the message.
Ctrl+V (or Alt+V) attaches a copied image as [image #N], else pastes the text;
Ctrl+Shift+V always pastes text. Backspace after a chip removes its image.";

pub fn help() -> String {
    let mut text = String::from("Type a message and press Enter to talk to the orchestrator.\n");
    for command in OPERATOR_COMMANDS {
        let usage = format!("/{} {}", command.name, command.args);
        let _ = writeln!(text, "  {:<23} {}", usage.trim_end(), command.about);
    }
    text.push_str(CHAT_HELP);
    text
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatInput {
    Empty,
    Say(String),
    Command(SlashCommand),
    /// A malformed command, with what to tell the operator.
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Help,
    Authority(String),
    Quit,
    Questions,
    Status,
    Queue {
        states: Vec<String>,
    },
    Item(String),
    Repos,
    Lessons,
    /// Attach the image file at this path to the next message.
    Image(String),
    /// Show a local-ship item's branch and diffstat.
    Diff(String),
    Pause(PauseTarget),
    Resume(PauseTarget),
}

pub fn parse_line(line: &str) -> ChatInput {
    let line = line.trim();
    if line.is_empty() {
        return ChatInput::Empty;
    }
    if line.starts_with("//") {
        // Preserve the escape across Aether delivery, whose user messages
        // also pass through the daemon's operator-command parser.
        return ChatInput::Say(line.to_owned());
    }
    let Some(command) = line.strip_prefix('/') else {
        return ChatInput::Say(line.to_owned());
    };
    let (name, rest) = split_word(command);
    match parse_command(&name.to_ascii_lowercase(), rest) {
        Ok(command) => ChatInput::Command(command),
        Err(message) => ChatInput::Invalid(message),
    }
}

fn parse_command(name: &str, rest: &str) -> Result<SlashCommand, String> {
    let no_args = |command: SlashCommand| match rest.is_empty() {
        true => Ok(command),
        false => Err(format!("/{name} takes no arguments")),
    };
    match name {
        "help" | "h" | "?" => no_args(SlashCommand::Help),
        "quit" | "exit" | "q" => no_args(SlashCommand::Quit),
        "progress" | "verbose" => Err(PROGRESS_MOVED.to_owned()),
        "questions" => no_args(SlashCommand::Questions),
        "status" => no_args(SlashCommand::Status),
        "repos" => no_args(SlashCommand::Repos),
        "lessons" => no_args(SlashCommand::Lessons),
        "queue" => Ok(SlashCommand::Queue {
            states: rest.split_whitespace().map(str::to_owned).collect(),
        }),
        "item" => match split_word(rest) {
            (id, "") if !id.is_empty() => Ok(SlashCommand::Item(id.to_owned())),
            _ => Err("usage: /item <id>".to_owned()),
        },
        "image" | "img" => match rest.is_empty() {
            true => Err("usage: /image <path>".to_owned()),
            false => Ok(SlashCommand::Image(rest.to_owned())),
        },
        "archon" => parse_archon(rest),
        // archond resolves and refuses these itself, so a refusal is posted too.
        "answer" | "merge" | "approve" | "reject" | "upgrade" | "update" | "watch" => Ok(
            SlashCommand::Authority(format!("/{name} {rest}").trim_end().to_owned()),
        ),
        "diff" => match split_word(rest) {
            (id, "") if !id.is_empty() => Ok(SlashCommand::Diff(id.to_owned())),
            _ => Err("usage: /diff <id>".to_owned()),
        },
        "a" => Err("use /answer <n> <text>".to_owned()),
        "pause" => parse_pause_target(rest, "pause").map(SlashCommand::Pause),
        "resume" => parse_pause_target(rest, "resume").map(SlashCommand::Resume),
        other => Err(format!("unknown command /{other}; /help lists them")),
    }
}

/// `/archon answer|approve|reject|merge …` is the same command as `/answer …`.
fn parse_archon(rest: &str) -> Result<SlashCommand, String> {
    let (verb, args) = split_word(rest);
    let verb = verb.to_ascii_lowercase();
    match verb.as_str() {
        "answer" | "approve" | "reject" | "merge" => parse_command(&verb, args),
        _ => Ok(SlashCommand::Authority(format!("/archon {rest}"))),
    }
}

fn parse_pause_target(rest: &str, verb: &str) -> Result<PauseTarget, String> {
    let words: Vec<&str> = rest.split_whitespace().collect();
    match words.as_slice() {
        [] => Ok(PauseTarget::Global { hard: false }),
        ["hard"] => Ok(PauseTarget::Global { hard: true }),
        ["repo", name] => Ok(PauseTarget::Repo {
            name: RepoRef((*name).to_owned()),
            hard: false,
        }),
        ["repo", name, "hard"] => Ok(PauseTarget::Repo {
            name: RepoRef((*name).to_owned()),
            hard: true,
        }),
        ["pipeline", name] => Ok(PauseTarget::Pipeline {
            name: (*name).to_owned(),
        }),
        ["item", id] => match QueueItemId::parse(id) {
            Ok(item) => Ok(PauseTarget::Item { item }),
            Err(error) => Err(format!("/{verb} item: {error}")),
        },
        _ => Err(format!(
            "usage: /{verb} [hard | repo <name> [hard] | pipeline <name> | item <qi_…>]"
        )),
    }
}

/// The first whitespace-separated word and the trimmed remainder.
fn split_word(text: &str) -> (&str, &str) {
    let text = text.trim();
    match text.split_once(char::is_whitespace) {
        Some((word, rest)) => (word, rest.trim()),
        None => (text, ""),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn repos_and_lessons_take_no_arguments() {
        assert_eq!(
            parse_line("/repos"),
            ChatInput::Command(SlashCommand::Repos)
        );
        assert_eq!(
            parse_line("/lessons"),
            ChatInput::Command(SlashCommand::Lessons)
        );
        assert!(matches!(parse_line("/repos x"), ChatInput::Invalid(_)));
    }

    use archon_core::id::QuestionId;

    use super::*;

    #[test]
    fn plain_lines_are_messages_and_blank_lines_nothing() {
        assert_eq!(
            parse_line("  hello there "),
            ChatInput::Say("hello there".into())
        );
        assert_eq!(parse_line("   "), ChatInput::Empty);
        assert_eq!(
            parse_line("//etc/hosts is odd"),
            ChatInput::Say("//etc/hosts is odd".into())
        );
        assert_eq!(
            parse_line("//archon resume --hard"),
            ChatInput::Say("//archon resume --hard".into())
        );
    }

    #[test]
    fn image_names_a_path_to_attach() {
        assert_eq!(
            parse_line("/image ~/shots/a b.png "),
            ChatInput::Command(SlashCommand::Image("~/shots/a b.png".into()))
        );
        assert_eq!(
            parse_line("/image"),
            ChatInput::Invalid("usage: /image <path>".into())
        );
        assert!(help().contains("Ctrl+Shift+V always pastes text"));
    }

    #[test]
    fn answers_go_to_archond_as_typed() {
        let authority = |text: &str| ChatInput::Command(SlashCommand::Authority(text.into()));
        assert_eq!(
            parse_line("/answer 2 go with option b"),
            authority("/answer 2 go with option b")
        );
        let id = QuestionId::new();
        let typed = format!("/answer {id} yes");
        assert_eq!(parse_line(&typed), authority(&typed));
        // archond refuses these and posts why, as it does for the phone.
        assert_eq!(parse_line("/answer 2"), authority("/answer 2"));
        assert_eq!(parse_line("/answer"), authority("/answer"));
        for retired in ["/a", "/a 3 yes", "/A sounds good"] {
            assert_eq!(
                parse_line(retired),
                ChatInput::Invalid("use /answer <n> <text>".into())
            );
        }
    }

    #[test]
    fn archon_verbs_are_the_whole_message_commands() {
        assert_eq!(
            parse_line("/archon answer 73 yes"),
            parse_line("/answer 73 yes")
        );
        assert_eq!(
            parse_line("/Archon merge qi_01 --ignore-checks"),
            parse_line("/merge qi_01 --ignore-checks")
        );
        for verb in ["approve", "reject"] {
            assert_eq!(
                parse_line(&format!("/archon {verb} 4 ok")),
                parse_line(&format!("/{verb} 4 ok"))
            );
        }
        assert_eq!(
            parse_line("/archon answer 73"),
            ChatInput::Command(SlashCommand::Authority("/answer 73".into()))
        );
        assert_eq!(
            parse_line("/archon pause --hard"),
            ChatInput::Command(SlashCommand::Authority("/archon pause --hard".into()))
        );
    }

    #[test]
    fn every_operator_command_is_known_and_in_the_help() {
        let help = help();
        for command in OPERATOR_COMMANDS {
            let line = format!("/{}", command.name);
            if let ChatInput::Invalid(message) = parse_line(&line) {
                assert!(!message.starts_with("unknown command"), "{line}: {message}");
            }
            assert!(
                help.contains(&format!("  {line} ")),
                "{line} is in the help"
            );
        }
        assert!(!help.contains("/a "), "{help}");
    }

    #[test]
    fn upgrade_and_watch_go_to_the_daemon_unchanged() {
        assert_eq!(
            parse_line("/upgrade restart"),
            ChatInput::Command(SlashCommand::Authority("/upgrade restart".into()))
        );
        assert_eq!(
            parse_line("/watch scratch"),
            ChatInput::Command(SlashCommand::Authority("/watch scratch".into()))
        );
        let help = help();
        assert!(help.contains("  /upgrade "), "{help}");
        assert!(help.contains("  /watch <repository>"), "{help}");
    }

    #[test]
    fn pause_and_resume_scopes() {
        assert_eq!(
            parse_line("/pause"),
            ChatInput::Command(SlashCommand::Pause(PauseTarget::Global { hard: false }))
        );
        assert_eq!(
            parse_line("/resume hard"),
            ChatInput::Command(SlashCommand::Resume(PauseTarget::Global { hard: true }))
        );
        assert_eq!(
            parse_line("/pause repo api"),
            ChatInput::Command(SlashCommand::Pause(PauseTarget::Repo {
                name: RepoRef("api".into()),
                hard: false,
            }))
        );
        assert_eq!(
            parse_line("/resume repo api hard"),
            ChatInput::Command(SlashCommand::Resume(PauseTarget::Repo {
                name: RepoRef("api".into()),
                hard: true,
            }))
        );
        let item = QueueItemId::new();
        assert_eq!(
            parse_line(&format!("/pause item {item}")),
            ChatInput::Command(SlashCommand::Pause(PauseTarget::Item { item }))
        );
        assert!(matches!(
            parse_line("/pause item nope"),
            ChatInput::Invalid(_)
        ));
        assert!(matches!(parse_line("/pause repo"), ChatInput::Invalid(_)));
    }

    #[test]
    fn simple_commands_and_unknown_ones() {
        assert_eq!(parse_line("/QUIT"), ChatInput::Command(SlashCommand::Quit));
        assert_eq!(
            parse_line("/verbose"),
            ChatInput::Invalid(PROGRESS_MOVED.to_owned())
        );
        assert_eq!(
            parse_line("/queue running failed"),
            ChatInput::Command(SlashCommand::Queue {
                states: vec!["running".into(), "failed".into()]
            })
        );
        assert!(matches!(parse_line("/status now"), ChatInput::Invalid(_)));
        assert!(matches!(parse_line("/item"), ChatInput::Invalid(_)));
        for typed in [
            "/merge qi_01 --ignore-checks",
            "/merge",
            "/merge qi_01 --admin",
        ] {
            assert_eq!(
                parse_line(typed),
                ChatInput::Command(SlashCommand::Authority(typed.into())),
                "archond takes the line as typed and posts any refusal"
            );
        }
        let ChatInput::Invalid(message) = parse_line("/frobnicate") else {
            panic!("unknown commands are refused");
        };
        assert!(message.contains("/help"));
    }
}
