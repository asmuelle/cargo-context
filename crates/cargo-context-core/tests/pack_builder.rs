//! Integration tests for `PackBuilder` end-to-end pack assembly: sections,
//! provenance manifests, budget accounting, and scrub behavior.

use std::path::PathBuf;

use cargo_context_core::pack::{DiffSource, FileProvenanceStatus};
use cargo_context_core::{Budget, BudgetStrategy, Finding, Pack, PackBuilder, Preset};

#[test]
fn builder_includes_prompt_section() {
    let pack = PackBuilder::new()
        .preset(Preset::Fix)
        .max_tokens(4000)
        .stdin_prompt("why does this fail?")
        .project_root(std::env::temp_dir())
        .build()
        .expect("build pack");
    assert_eq!(pack.schema, "cargo-context/v1");
    assert!(pack.sections.iter().any(|s| s.name.contains("Prompt")));
}

#[test]
fn builder_empty_workspace_is_valid() {
    let pack = PackBuilder::new()
        .preset(Preset::Fix)
        .project_root(std::env::temp_dir())
        .build()
        .expect("build pack");
    assert_eq!(pack.schema, "cargo-context/v1");
}

#[test]
fn json_roundtrip() {
    let pack = PackBuilder::new()
        .project_root(std::env::temp_dir())
        .build()
        .unwrap();
    let s = pack.render_json().unwrap();
    let _: Pack = serde_json::from_str(&s).unwrap();
}

#[test]
fn manifest_records_diff_range_filters_and_budget_decisions() {
    let tmp = tempfile::tempdir().unwrap();
    let pack = PackBuilder::new()
        .preset(Preset::Fix)
        .diff_range("HEAD~1..HEAD")
        .include_path("src/lib.rs")
        .exclude_path("src/secret.rs")
        .budget(Budget {
            max_tokens: 10,
            reserve_tokens: 0,
            strategy: BudgetStrategy::Priority,
        })
        .project_root(tmp.path())
        .build()
        .unwrap();

    assert_eq!(pack.manifest.preset, Preset::Fix);
    assert!(matches!(
        pack.manifest.diff_source,
        DiffSource::Range(ref range) if range == "HEAD~1..HEAD"
    ));
    assert_eq!(pack.manifest.path_filters.include, vec!["src/lib.rs"]);
    assert_eq!(pack.manifest.path_filters.exclude, vec!["src/secret.rs"]);
    assert_eq!(pack.manifest.budget.strategy, BudgetStrategy::Priority);
    assert!(
        pack.render_markdown().contains("Context Manifest"),
        "markdown should expose the human-readable manifest"
    );
}

#[test]
fn manifest_strings_are_scrubbed_before_output() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".cargo-context")).unwrap();
    std::fs::write(
        tmp.path().join(".cargo-context/scrub.yaml"),
        r#"
version: 1
patterns:
  - id: secret_path
    regex: 'secret-project'
    category: path
    severity: high
"#,
    )
    .unwrap();

    let pack = PackBuilder::new()
        .include_path("src/secret-project.rs")
        .diff_range("secret-project..HEAD")
        .project_root(tmp.path())
        .build()
        .unwrap();
    let json = pack.render_json().unwrap();

    assert!(!json.contains("secret-project"));
    assert!(json.contains("<REDACTED:path:"));
    assert!(!pack.scrub.is_empty());
    assert_eq!(pack.manifest.scrub.redactions, pack.scrub.redactions.len());
}

#[test]
fn scoped_file_path_redactions_are_reported() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".cargo-context")).unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(tmp.path().join("src/secret.rs"), "DB_PASSWORD=hunter2\n").unwrap();
    std::fs::write(
        tmp.path().join(".cargo-context/scrub.yaml"),
        r#"
version: 1
paths:
  redact_whole:
    - "src/secret.rs"
"#,
    )
    .unwrap();

    let pack = PackBuilder::new()
        .files_from(vec![PathBuf::from("src/secret.rs")])
        .project_root(tmp.path())
        .build()
        .unwrap();
    let out = pack.render_markdown();

    assert!(out.contains("[REDACTED FILE: src/secret.rs]"));
    assert!(!out.contains("hunter2"));
    assert!(
        pack.scrub
            .redactions
            .iter()
            .any(|r| r.rule_id == "path_redact_whole")
    );
    assert_eq!(pack.manifest.scrub.redactions, pack.scrub.redactions.len());
}

#[test]
fn manifest_tokens_are_counted_in_pack_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let pack = PackBuilder::new().project_root(tmp.path()).build().unwrap();

    assert!(pack.manifest.budget.manifest_tokens > 0);
    assert_eq!(pack.tokens_budget, pack.manifest.budget.tokens_budget);
    assert_eq!(pack.tokens_used, pack.manifest.budget.tokens_used);
    assert!(pack.tokens_used >= pack.manifest.budget.manifest_tokens);
}

#[test]
fn provenance_records_suppressed_and_multi_source_files() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(tmp.path().join("src/lib.rs"), "pub fn lib() {}\n").unwrap();
    std::fs::write(tmp.path().join("src/secret.rs"), "pub fn secret() {}\n").unwrap();

    let findings = vec![Finding {
        id: Some("f-lib".into()),
        primary_path: PathBuf::from("src/lib.rs"),
        kind: None,
        confidence: Some(0.9),
        severity: None,
        tier: None,
        evidence: None,
        suggested_action: None,
    }];

    let pack = PackBuilder::new()
        .files_from(vec![
            PathBuf::from("src/lib.rs"),
            PathBuf::from("src/secret.rs"),
        ])
        .impact_findings(findings)
        .exclude_path("src/secret.rs")
        .project_root(tmp.path())
        .build()
        .unwrap();

    let lib = pack
        .manifest
        .files
        .iter()
        .find(|f| f.path == "src/lib.rs")
        .expect("lib provenance");
    assert_eq!(lib.status, FileProvenanceStatus::Included);
    assert!(lib.sources.contains(&"files_from".to_string()));
    assert!(lib.sources.contains(&"impact_scope:f-lib".to_string()));

    let secret = pack
        .manifest
        .files
        .iter()
        .find(|f| f.path == "src/secret.rs")
        .expect("secret provenance");
    assert_eq!(secret.status, FileProvenanceStatus::Suppressed);
    assert_eq!(secret.reason.as_deref(), Some("--exclude-path"));
}

#[test]
fn impact_findings_take_precedence_over_files_from_in_builder() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("from_finding.rs"), "fn ff() {}\n").unwrap();
    std::fs::write(tmp.path().join("from_files_list.rs"), "fn fl() {}\n").unwrap();

    let pack = PackBuilder::new()
        .project_root(tmp.path())
        .files_from(vec![std::path::PathBuf::from("from_files_list.rs")])
        .impact_findings(vec![Finding {
            id: Some("f-only".into()),
            primary_path: std::path::PathBuf::from("from_finding.rs"),
            kind: None,
            confidence: Some(0.9),
            severity: None,
            tier: None,
            evidence: None,
            suggested_action: None,
        }])
        .build()
        .unwrap();

    let scoped = pack
        .sections
        .iter()
        .find(|s| s.name == "📂 Scoped Files")
        .expect("Scoped Files section emitted");
    assert!(
        scoped.content.contains("from_finding.rs"),
        "impact findings should drive the Scoped Files section:\n{}",
        scoped.content
    );
    assert!(
        !scoped.content.contains("from_files_list.rs"),
        "files_from should be superseded by impact_findings"
    );
}
