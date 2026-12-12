use super::*;
use archon_core::autonomy::ReviewLevel;
use std::collections::BTreeSet;

/// Minimum number of verification roles required by `level`.
pub fn min_roles(level: ReviewLevel) -> usize {
    match level {
        ReviewLevel::None => 0,
        ReviewLevel::Standard => 1,
        ReviewLevel::Strict => 2,
    }
}

/// Whether `path` is a documentation/prose-only file (not code or pipeline prompts).
pub fn is_doc_path(path: &str) -> bool {
    let clean = normalize_path(path);
    if clean.is_empty()
        || clean.starts_with("pipelines/")
        || clean.starts_with("docs/examples/pipelines/")
    {
        return false;
    }
    let file_name = clean.rsplit('/').next().unwrap_or(&clean);
    if matches!(
        file_name,
        "LICENSE" | "NOTICE" | "THIRD-PARTY-NOTICES" | "AUTHORS" | "PATENTS"
    ) {
        return true;
    }
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    matches!(
        ext.as_deref(),
        Some("md" | "markdown" | "rst" | "adoc" | "txt" | "png" | "jpg" | "jpeg" | "gif" | "webp")
    )
}

/// True only when at least one path is present and every path is documentation-only.
pub fn is_docs_only<S: AsRef<str>>(changed_paths: &[S]) -> bool {
    !changed_paths.is_empty() && changed_paths.iter().all(|p| is_doc_path(p.as_ref()))
}

/// A selected verification role and the vendor/provider running it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleAssignment {
    pub role: VerificationRole,
    pub vendor: String,
}

/// Context for validating role selection on a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionCheck {
    pub level: ReviewLevel,
    pub touches_code: bool,
    pub multiple_vendors_available: bool,
}

/// Validate a set of verification role assignments against level minimums,
/// the code-reviewer rule, uniqueness, max 3 roles, and vendor diversity for strict.
pub fn validate_selection(
    assignments: &[RoleAssignment],
    check: SelectionCheck,
) -> Result<(), String> {
    if check.level == ReviewLevel::None {
        return Ok(());
    }
    if assignments.len() > MAX_VERIFICATION_ROLES {
        return Err(format!(
            "at most {MAX_VERIFICATION_ROLES} verification roles may run (got {})",
            assignments.len()
        ));
    }
    let mut seen_roles = BTreeSet::new();
    for entry in assignments {
        if !seen_roles.insert(entry.role) {
            return Err(format!(
                "duplicate verification role `{}`: at most one agent per role",
                entry.role
            ));
        }
    }
    let min = min_roles(check.level);
    if assignments.len() < min {
        return Err(min_roles_error(check, assignments.len(), &seen_roles));
    }
    if check.touches_code && !seen_roles.contains(&VerificationRole::CodeReviewer) {
        return Err(
            "changes touching code must include the `code_reviewer` verification role".to_owned(),
        );
    }
    if check.level == ReviewLevel::Strict && check.multiple_vendors_available {
        let vendors: BTreeSet<String> = assignments
            .iter()
            .map(|a| a.vendor.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
            .collect();
        if vendors.len() < 2 {
            return Err(
                "strict review requires at least 2 verification roles from different vendors when multiple vendors are available"
                    .to_owned(),
            );
        }
    }
    assert!(
        assignments.len() >= min && assignments.len() <= MAX_VERIFICATION_ROLES,
        "validated selection lies within role bounds"
    );
    Ok(())
}

fn min_roles_error(check: SelectionCheck, got: usize, seen: &BTreeSet<VerificationRole>) -> String {
    let min = min_roles(check.level);
    assert!(got < min, "only called when below the role minimum");
    let missing_code =
        check.touches_code && got > 0 && !seen.contains(&VerificationRole::CodeReviewer);
    let note = if missing_code {
        " (missing `code_reviewer`)"
    } else {
        ""
    };
    format!(
        "review level `{}` requires at least {min} verification role(s), got {got}{note}",
        check.level
    )
}

/// Whether a fix diff changing `fix_changed_paths` materially touches `role`'s scope,
/// invalidating an earlier acceptance from that role.
pub fn fix_touches_role_scope<S: AsRef<str>>(
    role: VerificationRole,
    scope_paths: &[String],
    fix_changed_paths: &[S],
) -> bool {
    if fix_changed_paths.is_empty() {
        return false;
    }
    let matches_recorded = |path: &str| {
        scope_paths.iter().any(|scope| {
            let s = normalize_path(scope);
            !s.is_empty()
                && (path == s
                    || path.starts_with(&format!("{s}/"))
                    || s.starts_with(&format!("{path}/")))
        })
    };
    fix_changed_paths.iter().any(|raw| {
        let path = normalize_path(raw.as_ref());
        if path.is_empty() {
            return false;
        }
        if matches_recorded(&path) {
            return true;
        }
        match role {
            VerificationRole::CodeReviewer => !is_doc_path(&path),
            VerificationRole::Tester => is_test_or_surface_path(&path),
            VerificationRole::Qa => is_doc_or_contract_path(&path),
        }
    })
}

fn is_test_or_surface_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    let in_dir = [
        "tests/",
        "/tests/",
        "test/",
        "/test/",
        "e2e/",
        "/e2e/",
        "web/",
        "/web/",
        "ui/",
        "/ui/",
        "frontend/",
        "/frontend/",
        "cli/",
        "/cli/",
        "bin/",
        "/bin/",
        "routes/",
        "/routes/",
        "handlers/",
        "/handlers/",
    ]
    .iter()
    .any(|seg| lower.starts_with(seg.trim_start_matches('/')) || lower.contains(seg));
    let test_file = file.contains("_test.")
        || file.contains(".test.")
        || file.contains(".spec.")
        || file.starts_with("main.");
    in_dir || test_file
}

fn is_doc_or_contract_path(path: &str) -> bool {
    if is_doc_path(path) {
        return true;
    }
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    file.contains("config")
        || file.contains("schema")
        || matches!(
            file,
            "pipeline.toml" | "cargo.toml" | "package.json" | "makefile"
        )
        || lower.starts_with("pipelines/")
        || lower.contains("/proto/")
}
