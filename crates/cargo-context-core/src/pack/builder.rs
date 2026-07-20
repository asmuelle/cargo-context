//! [`PackBuilder`]: configures and assembles a [`Pack`] from collectors,
//! path filters, token budgeting, and scrubbing.

use std::path::{Path, PathBuf};

use crate::budget::{
    self, Budget, BudgetDecision, P_DIFF, P_ENTRY, P_ERROR, P_EXEMPT, P_MAP, P_TESTS, Priority,
};
use crate::collect::{self, Diff};
use crate::error::Result;
use crate::expand::{self, ExpandMode};
use crate::impact::Finding;
use crate::options::PackOptions;
use crate::scrub::{ScrubReport, Scrubber};
use crate::tokenize::Tokenizer;

use super::filters::{ScopeFilterReport, UserPathFilters};
use super::manifest::{
    BudgetManifest, DiffSource, FileProvenance, PackManifest, PathFilterManifest,
    ProvenanceBuilder, ScrubManifest, manifest_token_estimate,
};
use super::render::{
    mk_section, project_name, render_diagnostics, render_diff_ordered, render_entry, render_map,
    render_tests,
};
use super::{Pack, Preset, Section, impact};

#[derive(Debug, Clone)]
pub struct PackBuilder {
    preset: Preset,
    budget: Budget,
    tokenizer: Tokenizer,
    scrub: bool,
    expand_mode: ExpandMode,
    include_paths: Vec<String>,
    exclude_paths: Vec<String>,
    diff_range: Option<String>,
    project_root: Option<std::path::PathBuf>,
    stdin_prompt: Option<String>,
    files_from: Vec<std::path::PathBuf>,
    impact_findings: Vec<Finding>,
    impact_per_finding: bool,
}

impl Default for PackBuilder {
    fn default() -> Self {
        Self {
            preset: Preset::Custom,
            budget: Budget::default(),
            tokenizer: Tokenizer::Llama3,
            scrub: true,
            expand_mode: ExpandMode::default(),
            include_paths: Vec::new(),
            exclude_paths: Vec::new(),
            diff_range: None,
            project_root: None,
            stdin_prompt: None,
            files_from: Vec::new(),
            impact_findings: Vec::new(),
            impact_per_finding: false,
        }
    }
}

/// Mutable state threaded through the per-section collectors during
/// [`PackBuilder::build`].
struct BuildContext {
    root: PathBuf,
    scrubber: Scrubber,
    wants: SectionWants,
    path_filters: UserPathFilters,
    filter_report: ScopeFilterReport,
    provenance: ProvenanceBuilder,
    scrub_report: ScrubReport,
    candidates: Vec<(Priority, Section)>,
}

/// Explicitly scoped inputs (files-from lists, impact findings, forced
/// includes) after user path filters have been applied.
struct ScopeInputs {
    files_from: Vec<PathBuf>,
    impact_findings: Vec<Finding>,
    force_include_paths: Vec<PathBuf>,
}

/// Shared manifest fields that do not depend on budget allocation.
struct ManifestParts {
    diff_source: DiffSource,
    collectors: Vec<String>,
    path_filters: PathFilterManifest,
    files: Vec<FileProvenance>,
    total_budget: usize,
}

/// Budget-allocation results injected into a manifest snapshot.
#[derive(Default)]
struct BudgetFill {
    tokens_used: usize,
    manifest_tokens: usize,
    decisions: Vec<BudgetDecision>,
}

impl PackBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_options(options: PackOptions) -> Self {
        Self::new().options(options)
    }

    pub fn options(mut self, options: PackOptions) -> Self {
        self.preset = options.preset;
        self.budget = options.budget;
        self.tokenizer = options.tokenizer;
        self.scrub = options.scrub;
        self.expand_mode = options.expand_mode;
        self.include_paths = options.include_paths;
        self.exclude_paths = options.exclude_paths;
        self.diff_range = options.diff_range;
        self.project_root = options.project_root;
        self.stdin_prompt = options.stdin_prompt;
        self.files_from = options.files_from;
        self.impact_findings = options.impact_findings;
        self.impact_per_finding = options.impact_per_finding;
        self
    }

    pub fn preset(mut self, p: Preset) -> Self {
        self.preset = p;
        self
    }
    pub fn budget(mut self, b: Budget) -> Self {
        self.budget = b;
        self
    }
    pub fn max_tokens(mut self, n: usize) -> Self {
        self.budget.max_tokens = n;
        self
    }
    pub fn reserve_tokens(mut self, n: usize) -> Self {
        self.budget.reserve_tokens = n;
        self
    }
    pub fn tokenizer(mut self, t: Tokenizer) -> Self {
        self.tokenizer = t;
        self
    }
    pub fn scrub(mut self, on: bool) -> Self {
        self.scrub = on;
        self
    }
    pub fn expand_mode(mut self, m: ExpandMode) -> Self {
        self.expand_mode = m;
        self
    }
    pub fn include_path(mut self, path: impl Into<String>) -> Self {
        self.include_paths.push(path.into());
        self
    }
    pub fn exclude_path(mut self, path: impl Into<String>) -> Self {
        self.exclude_paths.push(path.into());
        self
    }

    /// Use an explicit Git diff range when collecting the Intent section.
    ///
    /// By default packs use the working tree and index diff against `HEAD`.
    /// Passing a range such as `HEAD~3..HEAD` makes the diff collector use
    /// that range instead; related-test discovery is seeded from the same
    /// filtered diff.
    pub fn diff_range(mut self, range: impl Into<String>) -> Self {
        self.diff_range = Some(range.into());
        self
    }
    pub fn project_root(mut self, p: impl Into<std::path::PathBuf>) -> Self {
        self.project_root = Some(p.into());
        self
    }
    pub fn stdin_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.stdin_prompt = Some(prompt.into());
        self
    }

    pub fn files_from(mut self, paths: Vec<std::path::PathBuf>) -> Self {
        self.files_from = paths;
        self
    }

    pub fn impact_findings(mut self, findings: Vec<Finding>) -> Self {
        self.impact_findings = findings;
        self
    }

    pub fn impact_per_finding(mut self, on: bool) -> Self {
        self.impact_per_finding = on;
        self
    }

    pub fn build(self) -> Result<Pack> {
        let root = self
            .project_root
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let scrubber = if self.scrub {
            Scrubber::with_workspace(&root)?
        } else {
            Scrubber::empty()
        };
        let path_filters = UserPathFilters::new(&self.include_paths, &self.exclude_paths)?;
        let filter_report = ScopeFilterReport::new(&path_filters);
        let provenance = ProvenanceBuilder::new(&root);
        let mut cx = BuildContext {
            root,
            scrubber,
            wants: SectionWants::for_preset(self.preset),
            path_filters,
            filter_report,
            provenance,
            scrub_report: ScrubReport::default(),
            candidates: Vec::new(),
        };

        self.collect_prompt(&mut cx);
        let visible_error_files = self.collect_diagnostics(&mut cx);
        let diff = self.collect_diff(&mut cx, &visible_error_files);
        self.collect_map(&mut cx);
        self.collect_entry(&mut cx);
        let scope = self.collect_scope_inputs(&mut cx);
        self.collect_impact_scope(&mut cx, &scope);
        self.collect_tests(&mut cx, diff.as_ref(), &scope);
        self.collect_macro_expansion(&mut cx, diff.as_ref());
        self.collect_filter_summary(&mut cx);
        self.scrub_candidates(&mut cx);

        self.assemble(cx)
    }

    /// User prompt piped via stdin; always budget-exempt.
    fn collect_prompt(&self, cx: &mut BuildContext) {
        if let Some(prompt) = &self.stdin_prompt {
            cx.candidates.push((
                P_EXEMPT,
                mk_section("📝 User Prompt", prompt, &self.tokenizer),
            ));
        }
    }

    /// Compiler diagnostics; returns the error-referenced files that survive
    /// user path filters (used to order the diff section).
    fn collect_diagnostics(&self, cx: &mut BuildContext) -> Vec<PathBuf> {
        let diagnostics = if cx.wants.errors {
            collect::last_error(&cx.root).ok()
        } else {
            None
        };
        let error_files: Vec<PathBuf> = diagnostics
            .as_ref()
            .map(|d| d.referenced_files())
            .unwrap_or_default();
        for path in &error_files {
            cx.provenance
                .record(path, "compiler_error", &cx.path_filters);
        }
        let visible_error_files: Vec<PathBuf> = error_files
            .iter()
            .filter(|p| cx.path_filters.allows(p))
            .cloned()
            .collect();

        if let Some(d) = diagnostics.as_ref()
            && !d.is_empty()
        {
            let content = render_diagnostics(d);
            cx.candidates.push((
                P_ERROR,
                mk_section("🚨 Current State (Errors)", &content, &self.tokenizer),
            ));
        }
        visible_error_files
    }

    /// Git diff (working tree or explicit range), filtered by user paths;
    /// returns the filtered diff for downstream collectors.
    fn collect_diff(&self, cx: &mut BuildContext, visible_error_files: &[PathBuf]) -> Option<Diff> {
        if !(cx.wants.diff || cx.wants.tests) {
            return None;
        }
        let diff = collect::git_diff(&cx.root, self.diff_range.as_deref())
            .ok()
            .map(|d| {
                for f in &d.files {
                    cx.provenance.record(&f.path, "diff", &cx.path_filters);
                }
                cx.filter_report.diff_files_excluded += d
                    .files
                    .iter()
                    .filter(|f| !cx.path_filters.allows(&f.path))
                    .count();
                cx.path_filters.filter_diff(d)
            });

        if cx.wants.diff
            && let Some(d) = diff.as_ref()
            && !d.is_empty()
        {
            cx.candidates.push((
                P_DIFF,
                mk_section(
                    "⚡ Intent (Git Diff)",
                    &render_diff_ordered(d, visible_error_files, &cx.scrubber),
                    &self.tokenizer,
                ),
            ));
        }
        diff
    }

    /// Workspace map from `cargo metadata`.
    fn collect_map(&self, cx: &mut BuildContext) {
        if cx.wants.map
            && let Some(content) = try_collect_map(&cx.root)
        {
            cx.candidates.push((
                P_MAP,
                mk_section("🗺️ Project Map", &content, &self.tokenizer),
            ));
        }
    }

    /// Entry-point signatures (main/lib skeletons).
    fn collect_entry(&self, cx: &mut BuildContext) {
        if cx.wants.entry
            && let Some((content, paths)) = try_collect_entry(&cx.root, &cx.path_filters)
        {
            for path in paths {
                cx.provenance.record_included(&path, "entry_point");
            }
            cx.candidates.push((
                P_ENTRY,
                mk_section("🧭 Entry Points", &content, &self.tokenizer),
            ));
        }
    }

    /// Apply user path filters to files-from lists, impact findings, and
    /// forced include paths, recording provenance and filter counts.
    fn collect_scope_inputs(&self, cx: &mut BuildContext) -> ScopeInputs {
        cx.filter_report.scoped_files_excluded += self
            .files_from
            .iter()
            .filter(|p| !cx.path_filters.allows(p))
            .count();
        for path in &self.files_from {
            cx.provenance.record(path, "files_from", &cx.path_filters);
        }
        let files_from = cx.path_filters.filter_paths(self.files_from.clone());

        cx.filter_report.impact_findings_excluded += self
            .impact_findings
            .iter()
            .filter(|f| !cx.path_filters.allows(&f.primary_path))
            .count();
        for finding in &self.impact_findings {
            let source = finding
                .id
                .as_ref()
                .map(|id| format!("impact_scope:{id}"))
                .unwrap_or_else(|| "impact_scope".to_string());
            cx.provenance
                .record(&finding.primary_path, &source, &cx.path_filters);
        }
        let impact_findings = cx
            .path_filters
            .filter_findings(self.impact_findings.clone());

        let force_include = cx.path_filters.force_include_paths(&cx.root);
        cx.filter_report.include_patterns_unmatched = force_include.unmatched_patterns;
        cx.filter_report.include_paths_excluded = force_include.excluded_matches;
        let force_include_paths = force_include.paths;
        for path in &force_include_paths {
            cx.provenance.record_included(path, "include_path");
        }

        ScopeInputs {
            files_from,
            impact_findings,
            force_include_paths,
        }
    }

    /// Scoped file sections: impact findings take precedence over files-from;
    /// forced include paths always get their own section.
    fn collect_impact_scope(&self, cx: &mut BuildContext, scope: &ScopeInputs) {
        if !scope.impact_findings.is_empty() {
            if self.impact_per_finding {
                for (idx, f) in scope.impact_findings.iter().enumerate() {
                    if let Some((name, collected)) =
                        impact::try_collect_per_finding(&cx.root, f, idx, &cx.scrubber)
                    {
                        cx.scrub_report
                            .redactions
                            .extend(collected.report.redactions);
                        cx.candidates.push((
                            P_DIFF,
                            mk_section(&name, &collected.content, &self.tokenizer),
                        ));
                    }
                }
            } else if let Some(collected) =
                impact::try_collect_scoped_findings(&cx.root, &scope.impact_findings, &cx.scrubber)
            {
                cx.scrub_report
                    .redactions
                    .extend(collected.report.redactions);
                cx.candidates.push((
                    P_DIFF,
                    mk_section("📂 Scoped Files", &collected.content, &self.tokenizer),
                ));
            }
        } else if !scope.files_from.is_empty()
            && let Some(collected) =
                impact::try_collect_scoped(&cx.root, &scope.files_from, &cx.scrubber)
        {
            cx.scrub_report
                .redactions
                .extend(collected.report.redactions);
            cx.candidates.push((
                P_DIFF,
                mk_section("📂 Scoped Files", &collected.content, &self.tokenizer),
            ));
        }
        if !scope.force_include_paths.is_empty()
            && let Some(collected) =
                impact::try_collect_scoped(&cx.root, &scope.force_include_paths, &cx.scrubber)
        {
            cx.scrub_report
                .redactions
                .extend(collected.report.redactions);
            cx.candidates.push((
                P_DIFF,
                mk_section("📌 Included Paths", &collected.content, &self.tokenizer),
            ));
        }
    }

    /// Tests related to any changed or scoped file.
    fn collect_tests(&self, cx: &mut BuildContext, diff: Option<&Diff>, scope: &ScopeInputs) {
        if !cx.wants.tests {
            return;
        }
        let mut changed: Vec<PathBuf> = diff
            .map(|d| d.files.iter().map(|f| f.path.clone()).collect())
            .unwrap_or_default();
        changed.extend(scope.files_from.iter().cloned());
        changed.extend(scope.impact_findings.iter().map(|f| f.primary_path.clone()));
        changed.extend(scope.force_include_paths.iter().cloned());
        if changed.is_empty() {
            return;
        }
        let Some((content, paths)) = try_collect_tests(&cx.root, &changed) else {
            return;
        };
        for path in paths {
            cx.provenance
                .record(&path, "related_test", &cx.path_filters);
        }
        cx.candidates.push((
            P_TESTS,
            mk_section("🎯 Related Tests", &content, &self.tokenizer),
        ));
    }

    /// Macro expansion via `cargo-expand`, when enabled and available.
    fn collect_macro_expansion(&self, cx: &mut BuildContext, diff: Option<&Diff>) {
        if self.expand_mode != ExpandMode::Off
            && let Some((content, paths)) =
                try_collect_expansion(&cx.root, self.expand_mode, diff, &cx.path_filters)
        {
            for path in paths {
                cx.provenance.record_included(&path, "macro_expansion");
            }
            cx.candidates.push((
                P_ENTRY,
                mk_section("🔍 Expanded Macros", &content, &self.tokenizer),
            ));
        }
    }

    /// Human-readable summary of active include/exclude filters.
    fn collect_filter_summary(&self, cx: &mut BuildContext) {
        if let Some(content) = cx.filter_report.render() {
            cx.candidates.push((
                P_MAP,
                mk_section("🔎 Scope Filters", &content, &self.tokenizer),
            ));
        }
    }

    /// Scrub every candidate section name and body, updating token estimates.
    fn scrub_candidates(&self, cx: &mut BuildContext) {
        if !self.scrub {
            return;
        }
        let BuildContext {
            scrubber,
            scrub_report,
            candidates,
            ..
        } = cx;
        for (_, s) in candidates.iter_mut() {
            let (scrubbed_name, name_report) = scrubber.scrub_with_report(&s.name);
            s.name = scrubbed_name;
            scrub_report.redactions.extend(name_report.redactions);

            let (scrubbed_content, content_report) = scrubber.scrub_with_report(&s.content);
            s.content = scrubbed_content;
            s.token_estimate = self.tokenizer.count(&s.content);
            scrub_report.redactions.extend(content_report.redactions);
        }
    }

    /// A manifest snapshot from the shared parts plus the given budget fill
    /// and the scrub report as it stands right now.
    fn manifest_snapshot(
        &self,
        parts: &ManifestParts,
        fill: BudgetFill,
        scrub_report: &ScrubReport,
    ) -> PackManifest {
        PackManifest {
            preset: self.preset,
            diff_source: parts.diff_source.clone(),
            collectors: parts.collectors.clone(),
            path_filters: parts.path_filters.clone(),
            files: parts.files.clone(),
            budget: BudgetManifest {
                max_tokens: self.budget.max_tokens,
                reserve_tokens: self.budget.reserve_tokens,
                tokens_budget: parts.total_budget,
                tokens_used: fill.tokens_used,
                manifest_tokens: fill.manifest_tokens,
                strategy: self.budget.strategy,
                decisions: fill.decisions,
            },
            scrub: ScrubManifest {
                enabled: self.scrub,
                redactions: scrub_report.redactions.len(),
                summary: scrub_report.summary(),
            },
        }
    }

    /// Allocate the token budget across candidate sections, finalize the
    /// manifest (including its own token overhead), and assemble the pack.
    fn assemble(self, mut cx: BuildContext) -> Result<Pack> {
        let parts = ManifestParts {
            diff_source: self
                .diff_range
                .clone()
                .map(DiffSource::Range)
                .unwrap_or(DiffSource::WorkingTree),
            collectors: cx.wants.labels(),
            path_filters: PathFilterManifest {
                include: cx.path_filters.include_paths.clone(),
                exclude: cx.path_filters.exclude_paths.clone(),
                unmatched_include: cx.filter_report.include_patterns_unmatched.clone(),
            },
            files: cx.provenance.finish(),
            total_budget: self.budget.effective(),
        };

        let preliminary_manifest =
            self.manifest_snapshot(&parts, BudgetFill::default(), &cx.scrub_report);
        let manifest_reserve = manifest_token_estimate(&preliminary_manifest, &self.tokenizer);
        let section_budget = Budget {
            max_tokens: parts.total_budget.saturating_sub(manifest_reserve),
            reserve_tokens: 0,
            strategy: self.budget.strategy,
        };

        let alloc = budget::allocate(cx.candidates, &section_budget, &self.tokenizer);

        let mut project = project_name(self.project_root.as_deref());
        if self.scrub {
            let (scrubbed_project, project_report) = cx.scrubber.scrub_with_report(&project);
            project = scrubbed_project;
            cx.scrub_report.redactions.extend(project_report.redactions);
        }

        let mut manifest = self.manifest_snapshot(
            &parts,
            BudgetFill {
                tokens_used: alloc.tokens_used,
                manifest_tokens: manifest_reserve,
                decisions: alloc.decisions.clone(),
            },
            &cx.scrub_report,
        );
        if self.scrub {
            let manifest_report = manifest.scrub_strings(&cx.scrubber);
            cx.scrub_report
                .redactions
                .extend(manifest_report.redactions);
        }
        let manifest_tokens = manifest_token_estimate(&manifest, &self.tokenizer);
        let tokens_used = alloc.tokens_used + manifest_tokens;
        manifest.budget.tokens_used = tokens_used;
        manifest.budget.manifest_tokens = manifest_tokens;
        manifest.scrub.redactions = cx.scrub_report.redactions.len();
        manifest.scrub.summary = cx.scrub_report.summary();

        if self.scrub {
            cx.scrubber.log_redactions(&cx.scrub_report)?;
        }

        Ok(Pack {
            schema: "cargo-context/v1".into(),
            project,
            sections: alloc.kept,
            tokens_used,
            tokens_budget: parts.total_budget,
            tokenizer: self.tokenizer.label().into(),
            dropped: alloc.dropped,
            manifest,
            scrub: cx.scrub_report,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct SectionWants {
    map: bool,
    errors: bool,
    diff: bool,
    entry: bool,
    tests: bool,
}

impl SectionWants {
    fn for_preset(p: Preset) -> Self {
        match p {
            Preset::Fix => Self {
                map: false,
                errors: true,
                diff: true,
                entry: false,
                tests: true,
            },
            Preset::Feature => Self {
                map: true,
                errors: false,
                diff: true,
                entry: true,
                tests: true,
            },
            Preset::Custom => Self {
                map: true,
                errors: false,
                diff: true,
                entry: true,
                tests: true,
            },
        }
    }

    fn labels(self) -> Vec<String> {
        let mut out = Vec::new();
        if self.errors {
            out.push("errors".into());
        }
        if self.diff {
            out.push("diff".into());
        }
        if self.map {
            out.push("map".into());
        }
        if self.entry {
            out.push("entry".into());
        }
        if self.tests {
            out.push("tests".into());
        }
        out
    }
}

fn try_collect_map(root: &Path) -> Option<String> {
    collect::cargo_metadata(root).ok().map(render_map)
}

fn try_collect_expansion(
    root: &Path,
    mode: ExpandMode,
    diff: Option<&Diff>,
    path_filters: &UserPathFilters,
) -> Option<(String, Vec<PathBuf>)> {
    if matches!(mode, ExpandMode::Off) {
        return None;
    }
    if !expand::expand_available() {
        return None;
    }
    let meta = collect::cargo_metadata(root).ok()?;

    if matches!(mode, ExpandMode::Auto) {
        let has_rust = diff
            .map(|d| {
                d.files
                    .iter()
                    .any(|f| f.path.extension().and_then(|e| e.to_str()) == Some("rs"))
            })
            .unwrap_or(false);
        if !has_rust {
            return None;
        }
    }

    let mut out = String::new();
    let mut expanded_any = false;
    let mut paths = Vec::new();
    for member in &meta.members {
        let dir = match member.manifest_path.parent() {
            Some(d) => d,
            None => continue,
        };
        let lib = dir.join("src/lib.rs");
        let main = dir.join("src/main.rs");
        let target = if lib.exists() {
            lib
        } else if main.exists() {
            main
        } else {
            continue;
        };
        if !path_filters.allows(&target) {
            continue;
        }
        match expand::expand_file(&meta.workspace_root, &member.name, &target) {
            Ok(Some(text)) => {
                paths.push(target.clone());
                out.push_str(&format!(
                    "### `{}` — {} (expanded)\n```rust\n{}\n```\n\n",
                    target.display(),
                    member.name,
                    text.trim_end()
                ));
                expanded_any = true;
            }
            Ok(None) | Err(_) => continue,
        }
    }
    if expanded_any {
        Some((out, paths))
    } else {
        None
    }
}

fn try_collect_tests(
    root: &Path,
    changed: &[std::path::PathBuf],
) -> Option<(String, Vec<PathBuf>)> {
    let rt = collect::related_tests(root, changed).ok()?;
    if rt.is_empty() {
        None
    } else {
        let paths = rt.files.iter().map(|f| f.path.clone()).collect();
        Some((render_tests(&rt), paths))
    }
}

fn try_collect_entry(
    root: &Path,
    path_filters: &UserPathFilters,
) -> Option<(String, Vec<PathBuf>)> {
    let mut ep = collect::entry_points(root).ok()?;
    ep.files.retain(|f| path_filters.allows(&f.path));
    if ep.is_empty() {
        None
    } else {
        let paths = ep.files.iter().map(|f| f.path.clone()).collect();
        Some((render_entry(&ep), paths))
    }
}
