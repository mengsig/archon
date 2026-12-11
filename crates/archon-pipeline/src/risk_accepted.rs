//! The direct build of an item whose operator accepted the risk
//! (`autonomy.escalate = off`): its prompt trades the escalation for risky
//! work for an instruction to build it and list every risk it takes. Every
//! other reason to escalate stays, and an item without it is untouched.

use archon_core::error::ArchonError;

use crate::spec::PipelineSpec;

/// The direct pipeline's build prompt.
pub const DIRECT_PROMPT: &str = "implement.md";

/// How the direct build prompt tells its lead to escalate risky work.
pub const RISK_ESCALATION: &str = "If it needs review or
   turns out risky (security, concurrency, locking, a data migration, a
   public API break, CI) or reaches into code it depends on beyond the task,
   commit nothing and escalate as your contract says, adding \"re-queue on
   adaptive\" to the error.";

/// The heading the lead lists the risks it took under, in `pr.body` and its summary.
pub const RISKS_HEADING: &str = "Risks accepted by the operator";

/// What replaces [`RISK_ESCALATION`], citing the operator as `citation`.
fn accepted(citation: &str) -> String {
    assert!(!citation.trim().is_empty(), "the operator is cited");
    let citation = citation.replace("{{", "{{{{");
    format!(
        "The operator accepted the risk
   for this item ({citation}). Build it even where it turns out risky
   (security, concurrency, locking, a data migration, a public API break,
   CI): do NOT escalate for security, concurrency, migration or public-API
   risk. Instead list every such risk you find in a \"{RISKS_HEADING}\"
   section of `pr.body` and of your summary: what it is, where, why it is
   risky and what a review would check. Escalation for other reasons stays:
   if it reaches into code it depends on beyond the task, you lack access, a
   dependency blocks it or your contract cannot be met, commit nothing and
   escalate as your contract says."
    )
}

/// `spec`, the direct pipeline, with its build prompt accepting the risk
/// the operator accepted in `citation`. A customised prompt that words its
/// escalation otherwise gets the instruction as a closing section instead.
pub fn accept_risk(spec: &PipelineSpec, citation: &str) -> Result<PipelineSpec, ArchonError> {
    assert!(!citation.trim().is_empty(), "the operator is cited");
    // A steer that switched an item to direct keeps the spec's old name.
    let prompt = spec.prompts.get(DIRECT_PROMPT).ok_or_else(|| {
        ArchonError::Pipeline(format!(
            "pipeline {:?} has no {DIRECT_PROMPT} prompt to accept risk in",
            spec.name()
        ))
    })?;
    let rewritten = match prompt.matches(RISK_ESCALATION).count() {
        1 => prompt.replacen(RISK_ESCALATION, &accepted(citation), 1),
        _ => format!(
            "{}\n\n## {RISKS_HEADING}\n\nThis overrides any instruction above to escalate \
             risky work. {}\n",
            prompt.trim_end(),
            accepted(citation)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        ),
    };
    assert_ne!(&rewritten, prompt, "accepting the risk changes the prompt");
    let mut accepted_spec = spec.clone();
    accepted_spec
        .prompts
        .insert(DIRECT_PROMPT.to_owned(), rewritten);
    Ok(accepted_spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::DEFAULT_PIPELINE;
    use crate::template;

    fn direct() -> PipelineSpec {
        crate::Catalog::builtin()
            .get(DEFAULT_PIPELINE)
            .expect("direct is built in")
            .clone()
    }

    fn vars() -> std::collections::BTreeMap<String, String> {
        template::KNOWN_VARIABLES
            .iter()
            .map(|name| ((*name).to_owned(), format!("<{name}>")))
            .collect()
    }

    #[test]
    fn the_direct_prompt_words_its_risk_escalation_once() {
        let prompt = &direct().prompts[DIRECT_PROMPT];
        assert_eq!(prompt.matches(RISK_ESCALATION).count(), 1);
        assert!(!prompt.contains(RISKS_HEADING));
    }

    #[test]
    fn an_accepted_risk_is_built_listed_and_cited_and_other_escalation_stays() {
        let citation = "inbox 14, operator at 2026-12-10 21:00 UTC: \"POC, accept the {{risk}}\"";
        let spec = accept_risk(&direct(), citation).unwrap();
        let rendered = template::render(&spec.prompts[DIRECT_PROMPT], &vars()).unwrap();
        assert!(!rendered.contains(RISK_ESCALATION));
        let flat = rendered.split_whitespace().collect::<Vec<_>>().join(" ");
        for said in [
            "The operator accepted the risk",
            "inbox 14, operator at 2026-12-10 21:00 UTC: \"POC, accept the {{risk}}\"",
            "do NOT escalate for security, concurrency, migration or public-API",
            "\"Risks accepted by the operator\"",
            "what a review would check",
            "reaches into code it depends on beyond the task, you lack access",
            "a dependency blocks it or your contract cannot be met",
            "escalate as your contract says",
        ] {
            assert!(flat.contains(said), "{said:?} in\n{rendered}");
        }
        let before = template::render(&direct().prompts[DIRECT_PROMPT], &vars()).unwrap();
        let unchanged: Vec<_> = before.split(RISK_ESCALATION).collect();
        assert!(rendered.starts_with(unchanged[0]) && rendered.ends_with(unchanged[1]));
    }

    #[test]
    fn a_prompt_worded_otherwise_gets_a_closing_section() {
        let mut custom = direct();
        custom.prompts.insert(
            DIRECT_PROMPT.to_owned(),
            "# {{task.title}}\n\nEscalate risk.\n".into(),
        );
        let spec = accept_risk(&custom, "inbox 3").unwrap();
        let prompt = &spec.prompts[DIRECT_PROMPT];
        assert!(prompt.starts_with("# {{task.title}}\n\nEscalate risk.\n\n## Risks accepted"));
        assert!(prompt.contains("This overrides any instruction above"));
        template::render(prompt, &vars()).unwrap();
    }
}
