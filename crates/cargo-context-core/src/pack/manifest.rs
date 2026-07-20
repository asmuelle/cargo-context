//! Pack provenance manifest: what was collected, filtered, budgeted, and
//! scrubbed, plus per-file attribution.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::budget::{self, BudgetDecision, BudgetStrategy};
use crate::scrub::{ScrubReport, Scrubber};
use crate::tokenize::Tokenizer;

use super::Preset;
use super::filters::UserPathFilters;

impl BudgetStrategy {
    fn label(self) -> &'static str {
        match self {
            Self::Priority => "priority",
            Self::Proportional => "proportional",
            Self::Truncate => "truncate",
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PackManifest {
    pub preset: Preset,
    pub diff_source: DiffSource,
    pub collectors: Vec<String>,
    pub path_filters: PathFilterManifest,
    pub files: Vec<FileProvenance>,
    pub budget: BudgetManifest,
    pub scrub: ScrubManifest,
}

impl PackManifest {
    pub(crate) fn render_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("- Preset: `{}`\n", self.preset.label()));
        out.push_str(&format!("- Diff source: `{}`\n", self.diff_source.label()));
        if !self.collectors.is_empty() {
            out.push_str(&format!(
                "- Collectors: `{}`\n",
                self.collectors.join("`, `")
            ));
        }
        out.push_str(&format!(
            "- Budget: `{}` strategy, {}/{} tokens",
            self.budget.strategy.label(),
            self.budget.tokens_used,
            self.budget.tokens_budget
        ));
        if self.budget.manifest_tokens > 0 {
            out.push_str(&format!(" (manifest: {})", self.budget.manifest_tokens));
        }
        let changed = self
            .budget
            .decisions
            .iter()
            .filter(|d| !matches!(d.outcome, budget::BudgetOutcome::Kept))
            .count();
        if changed > 0 {
            out.push_str(&format!(", {changed} section decision(s)"));
        }
        out.push('\n');
        out.push_str(&format!(
            "- Scrub: {} redaction(s){}\n",
            self.scrub.redactions,
            if self.scrub.enabled {
                ""
            } else {
                " (disabled)"
            }
        ));
        if !self.path_filters.include.is_empty() {
            out.push_str(&format!(
                "- Include filters: `{}`\n",
                self.path_filters.include.join("`, `")
            ));
        }
        if !self.path_filters.exclude.is_empty() {
            out.push_str(&format!(
                "- Exclude filters: `{}`\n",
                self.path_filters.exclude.join("`, `")
            ));
        }
        let included = self
            .files
            .iter()
            .filter(|f| matches!(f.status, FileProvenanceStatus::Included))
            .count();
        let suppressed = self
            .files
            .iter()
            .filter(|f| matches!(f.status, FileProvenanceStatus::Suppressed))
            .count();
        if included > 0 || suppressed > 0 {
            out.push_str(&format!(
                "- Files: {included} included, {suppressed} suppressed\n"
            ));
        }
        out
    }

    pub(crate) fn render_plain_indented(&self, indent: &str) -> String {
        self.render_markdown()
            .lines()
            .map(|line| format!("{indent}{line}\n"))
            .collect()
    }

    pub(crate) fn scrub_strings(&mut self, scrubber: &Scrubber) -> ScrubReport {
        let mut report = ScrubReport::default();

        if let DiffSource::Range(range) = &mut self.diff_source {
            scrub_string(range, scrubber, &mut report);
        }
        scrub_strings(&mut self.collectors, scrubber, &mut report);
        scrub_strings(&mut self.path_filters.include, scrubber, &mut report);
        scrub_strings(&mut self.path_filters.exclude, scrubber, &mut report);
        scrub_strings(
            &mut self.path_filters.unmatched_include,
            scrubber,
            &mut report,
        );
        for file in &mut self.files {
            scrub_string(&mut file.path, scrubber, &mut report);
            scrub_strings(&mut file.sources, scrubber, &mut report);
            if let Some(reason) = &mut file.reason {
                scrub_string(reason, scrubber, &mut report);
            }
        }
        for decision in &mut self.budget.decisions {
            scrub_string(&mut decision.section, scrubber, &mut report);
            if let Some(reason) = &mut decision.reason {
                scrub_string(reason, scrubber, &mut report);
            }
        }
        scrub_string(&mut self.scrub.summary, scrubber, &mut report);

        report
    }
}

fn scrub_strings(values: &mut [String], scrubber: &Scrubber, report: &mut ScrubReport) {
    for value in values {
        scrub_string(value, scrubber, report);
    }
}

fn scrub_string(value: &mut String, scrubber: &Scrubber, report: &mut ScrubReport) {
    let (scrubbed, string_report) = scrubber.scrub_with_report(value);
    *value = scrubbed;
    report.redactions.extend(string_report.redactions);
}

pub(crate) fn manifest_token_estimate(manifest: &PackManifest, tokenizer: &Tokenizer) -> usize {
    let rendered_tokens = tokenizer.count(&manifest.render_markdown());
    let json_tokens = serde_json::to_string(manifest)
        .map(|json| tokenizer.count(&json))
        .unwrap_or(rendered_tokens);
    rendered_tokens.max(json_tokens)
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PathFilterManifest {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub unmatched_include: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileProvenance {
    pub path: String,
    pub sources: Vec<String>,
    pub status: FileProvenanceStatus,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileProvenanceStatus {
    Included,
    Suppressed,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct BudgetManifest {
    pub max_tokens: usize,
    pub reserve_tokens: usize,
    pub tokens_budget: usize,
    pub tokens_used: usize,
    #[serde(default)]
    pub manifest_tokens: usize,
    pub strategy: BudgetStrategy,
    pub decisions: Vec<BudgetDecision>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ScrubManifest {
    pub enabled: bool,
    pub redactions: usize,
    pub summary: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "range", rename_all = "snake_case")]
pub enum DiffSource {
    #[default]
    WorkingTree,
    Range(String),
}

impl DiffSource {
    fn label(&self) -> &str {
        match self {
            Self::WorkingTree => "working-tree",
            Self::Range(range) => range.as_str(),
        }
    }
}

/// Accumulates per-file attribution (which collector surfaced a file, and
/// whether user filters suppressed it) while a pack is being built.
#[derive(Debug)]
pub(crate) struct ProvenanceBuilder {
    root: PathBuf,
    files: BTreeMap<String, FileTrace>,
}

#[derive(Debug, Default)]
struct FileTrace {
    sources: BTreeSet<String>,
    status: Option<FileProvenanceStatus>,
    reason: Option<String>,
}

impl ProvenanceBuilder {
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            files: BTreeMap::new(),
        }
    }

    pub(crate) fn record(&mut self, path: &Path, source: &str, filters: &UserPathFilters) {
        let path_key = self.path_key(path);
        let allowed = filters.allows(path);
        let trace = self.files.entry(path_key).or_default();
        trace.sources.insert(source.to_string());
        if allowed {
            trace.status = Some(FileProvenanceStatus::Included);
        } else {
            trace.status = Some(FileProvenanceStatus::Suppressed);
            trace.reason = Some("--exclude-path".into());
        }
    }

    pub(crate) fn record_included(&mut self, path: &Path, source: &str) {
        let path_key = self.path_key(path);
        let trace = self.files.entry(path_key).or_default();
        trace.sources.insert(source.to_string());
        trace.status = Some(FileProvenanceStatus::Included);
    }

    fn path_key(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }

    pub(crate) fn finish(self) -> Vec<FileProvenance> {
        self.files
            .into_iter()
            .map(|(path, trace)| FileProvenance {
                path,
                sources: trace.sources.into_iter().collect(),
                status: trace.status.unwrap_or(FileProvenanceStatus::Included),
                reason: trace.reason,
            })
            .collect()
    }
}
