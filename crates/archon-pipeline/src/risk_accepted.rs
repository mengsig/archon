//! The direct build of an item whose operator accepted the risk
//! (`autonomy.escalate = off`): its prompt trades the escalation for risky
//! work for an instruction to build it and list every risk it takes. Every
//! other reason to escalate stays, and an item without it is untouched.

use archon_core::catalog::{StageKind, WorkspaceMode};
use archon_core::error::ArchonError;

use crate::spec::PipelineSpec;

/// The built-in direct pipeline's build prompt.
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

/// The prompt file of `spec`'s build: in a pipeline that ships commits from
/// a worktree, its one stage that can commit, a work stage bound to no other
/// stage, whatever its file is named.
fn build_prompt(spec: &PipelineSpec) -> Result<&str, ArchonError> {
    let refuse = |why: String| {
        Err(ArchonError::Pipeline(format!(
            "pipeline {:?} {why}, so no build prompt can accept the risk",
            spec.name()
        )))
    };
    if spec.file.pipeline.ship.is_none() {
        return refuse("ships no commits ([pipeline.ship] is missing)".into());
    }
    if spec.file.pipeline.workspace != WorkspaceMode::Worktree {
        return refuse("builds in no worktree".into());
    }
    let committing: Vec<_> = (spec.file.stages.iter())
        .filter(|stage| matches!(stage.kind, StageKind::Work | StageKind::Team))
        .collect();
    let [build] = committing.as_slice() else {
        let ids: Vec<_> = committing.iter().map(|stage| stage.id.as_str()).collect();
        return refuse(format!(
            "has {} stages that can commit ({ids:?}) where its build must be the one",
            ids.len()
        ));
    };
    if build.kind != StageKind::Work {
        return refuse(format!("builds in team stage {:?}", build.id));
    }
    let sharing = (spec.file.stages.iter())
        .find(|stage| stage.id != build.id && stage.prompt == build.prompt);
    if let Some(other) = sharing {
        return refuse(format!(
            "binds {:?} to its build {:?} and to stage {:?} too",
            build.prompt, build.id, other.id
        ));
    }
    assert!(!build.prompt.is_empty(), "a stage names its prompt");
    Ok(&build.prompt)
}

/// `spec`, the direct pipeline, with its build prompt accepting the risk
/// the operator accepted in `citation`. A customised prompt that words its
/// escalation otherwise gets the instruction as a closing section instead.
/// The build is chosen by its stage, never by its prompt's file name.
pub fn accept_risk(spec: &PipelineSpec, citation: &str) -> Result<PipelineSpec, ArchonError> {
    assert!(!citation.trim().is_empty(), "the operator is cited");
    let name = build_prompt(spec)?;
    let prompt = spec.prompts.get(name).ok_or_else(|| {
        ArchonError::Pipeline(format!(
            "pipeline {:?} has no {name} prompt to accept risk in",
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
    accepted_spec.prompts.insert(name.to_owned(), rewritten);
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

    /// A repository override of `direct` whose build reads `build.md` and
    /// whose stage after it, of `kind`, reads `prompt`; `ship` is shipped.
    fn overridden(kind: &str, prompt: &str, ship: &str) -> (tempfile::TempDir, PipelineSpec) {
        discovered(&format!(
            "[pipeline.ship]\nstage = \"{ship}\"\n\n[[stage]]\nid = \"build\"\n\
             kind = \"work\"\nprompt = \"build.md\"\n\n[[stage]]\nid = \"report\"\n\
             kind = \"{kind}\"\nprompt = \"{prompt}\"\n"
        ))
    }

    /// A repository override of `direct` declaring `body` (its ship and stages)
    /// with `build.md` and `implement.md` both holding the built-in prompt.
    fn discovered(body: &str) -> (tempfile::TempDir, PipelineSpec) {
        let repo = tempfile::tempdir().unwrap();
        let dir = archon_core::paths::repo_archon_dir(repo.path())
            .join("pipelines")
            .join(DEFAULT_PIPELINE);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = format!(
            "[pipeline]\nname = \"direct\"\ndescription = \"override\"\nversion = 1\n\
             workspace = \"worktree\"\nrequires_repo = true\n\n{body}"
        );
        std::fs::write(dir.join(crate::catalog::PIPELINE_FILE), manifest).unwrap();
        let builtin = &direct().prompts[DIRECT_PROMPT];
        for name in ["build.md", "implement.md"] {
            std::fs::write(dir.join(name), builtin).unwrap();
        }
        let sources = crate::catalog::CatalogSources {
            user_dir: None,
            repo_root: Some(repo.path().to_path_buf()),
            disabled: Vec::new(),
        };
        let catalog = crate::Catalog::discover(&sources).unwrap();
        assert!(catalog.problems().is_empty(), "{:?}", catalog.problems());
        let spec = catalog.get(DEFAULT_PIPELINE).unwrap().clone();
        assert_eq!(spec.source, archon_core::catalog::PipelineSource::Repo);
        (repo, spec)
    }

    #[test]
    fn an_override_has_the_risk_accepted_in_its_build_prompt_not_by_file_name() {
        let (_repo, spec) = overridden("report", "implement.md", "build");
        let accepted = accept_risk(&spec, "inbox 9").unwrap();
        assert!(!accepted.prompts["build.md"].contains(RISK_ESCALATION));
        assert!(accepted.prompts["build.md"].contains("The operator accepted the risk"));
        assert_eq!(
            accepted.prompts[DIRECT_PROMPT], spec.prompts[DIRECT_PROMPT],
            "the report's prompt stays as written"
        );
        assert_eq!(accepted.file, spec.file);
    }

    #[test]
    fn an_ambiguous_or_read_only_build_is_refused() {
        // The later work stage is the one shipped, yet the build is the first.
        let (_repo, two) = overridden("work", "implement.md", "report");
        let refused = accept_risk(&two, "inbox 9").unwrap_err();
        assert!(
            refused.to_string().contains("2 stages that can commit"),
            "{refused}"
        );
        let (_repo, shared) = overridden("report", "build.md", "build");
        let refused = accept_risk(&shared, "inbox 9").unwrap_err();
        assert!(
            refused.to_string().contains("stage \"report\" too"),
            "{refused}"
        );
        assert!(refused.to_string().contains("\"build.md\""), "{refused}");
        let mut unshipped = direct();
        unshipped.file.pipeline.ship = None;
        let refused = accept_risk(&unshipped, "inbox 9").unwrap_err();
        assert!(
            refused.to_string().contains("ships no commits"),
            "{refused}"
        );
        let mut readonly = direct();
        readonly.file.pipeline.workspace = WorkspaceMode::RepoReadonly;
        let refused = accept_risk(&readonly, "inbox 9").unwrap_err();
        assert!(refused.to_string().contains("no worktree"), "{refused}");
    }

    /// QA-1: the report shipped after the build may commit too, so which
    /// prompt is the build's is ambiguous: refused, neither prompt rewritten.
    #[test]
    fn a_shipped_work_report_after_the_build_is_refused_not_rewritten() {
        let (_repo, spec) = overridden("work", "implement.md", "report");
        assert_eq!(spec.file.pipeline.ship.as_ref().unwrap().stage, "report");
        let ids: Vec<_> = spec.file.stages.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["build", "report"], "the build comes first");
        let refused = accept_risk(&spec, "inbox 9").unwrap_err().to_string();
        assert!(
            refused.contains("2 stages that can commit ([\"build\", \"report\"])"),
            "{refused}"
        );
        assert_eq!(spec.prompts["build.md"], direct().prompts[DIRECT_PROMPT]);
        assert_eq!(spec.prompts[DIRECT_PROMPT], direct().prompts[DIRECT_PROMPT]);
    }

    #[test]
    fn a_read_only_ship_stage_rewrites_the_build_and_a_legacy_ship_agent_is_refused() {
        let (_repo, reviewed) = discovered(
            "[pipeline.ship]\nstage = \"report\"\n\n[[stage]]\nid = \"build\"\n\
             kind = \"work\"\nprompt = \"build.md\"\n\n[[stage]]\nid = \"report\"\n\
             kind = \"review\"\nprompt = \"implement.md\"\ngate = \"all_pass\"\n",
        );
        let accepted = accept_risk(&reviewed, "inbox 9").unwrap();
        assert!(!accepted.prompts["build.md"].contains(RISK_ESCALATION));
        assert_eq!(
            accepted.prompts[DIRECT_PROMPT], reviewed.prompts[DIRECT_PROMPT],
            "the shipped review's prompt stays as written"
        );
        let (_repo, legacy) = discovered(
            "[[stage]]\nid = \"build\"\nkind = \"work\"\nprompt = \"build.md\"\n\n\
             [[stage]]\nid = \"ship\"\nkind = \"ship\"\nprompt = \"implement.md\"\n",
        );
        assert!(legacy.file.pipeline.ship.is_none(), "an agent ships it");
        let refused = accept_risk(&legacy, "inbox 9").unwrap_err().to_string();
        assert!(refused.contains("[pipeline.ship] is missing"), "{refused}");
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
