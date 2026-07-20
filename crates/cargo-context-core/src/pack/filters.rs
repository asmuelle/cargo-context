//! User-supplied include/exclude path filtering for pack candidates.

use std::path::{Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};

use crate::collect::Diff;
use crate::error::{Error, Result};
use crate::impact::Finding;

#[derive(Debug, Default)]
pub(crate) struct UserPathFilters {
    pub(crate) include_paths: Vec<String>,
    pub(crate) exclude_paths: Vec<String>,
    exclude: Option<GlobSet>,
}

impl UserPathFilters {
    pub(crate) fn new(include_paths: &[String], exclude_paths: &[String]) -> Result<Self> {
        Ok(Self {
            include_paths: include_paths.to_vec(),
            exclude_paths: exclude_paths.to_vec(),
            exclude: build_globset(exclude_paths)?,
        })
    }

    pub(crate) fn allows(&self, path: &Path) -> bool {
        !self.matches_exclude(path)
    }

    fn matches_exclude(&self, path: &Path) -> bool {
        self.exclude
            .as_ref()
            .map(|gs| gs.is_match(path))
            .unwrap_or(false)
    }

    pub(crate) fn filter_paths(&self, paths: Vec<PathBuf>) -> Vec<PathBuf> {
        paths.into_iter().filter(|p| self.allows(p)).collect()
    }

    pub(crate) fn filter_findings(&self, findings: Vec<Finding>) -> Vec<Finding> {
        findings
            .into_iter()
            .filter(|f| self.allows(&f.primary_path))
            .collect()
    }

    pub(crate) fn filter_diff(&self, mut diff: Diff) -> Diff {
        diff.files.retain(|f| self.allows(&f.path));
        diff
    }

    pub(crate) fn force_include_paths(&self, root: &Path) -> ForceIncludeResult {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut unmatched = Vec::new();
        let mut excluded_matches = 0_usize;
        for pattern in &self.include_paths {
            if is_glob_pattern(pattern) {
                let Ok(glob) = Glob::new(pattern) else {
                    continue;
                };
                let mut builder = GlobSetBuilder::new();
                builder.add(glob);
                let Ok(set) = builder.build() else {
                    continue;
                };
                let before = out.len();
                excluded_matches +=
                    self.collect_matching_files(root, root, &set, &mut seen, &mut out);
                if out.len() == before {
                    unmatched.push(pattern.clone());
                }
            } else {
                let path = PathBuf::from(pattern);
                if self.allows(&path) {
                    if seen.insert(path.clone()) {
                        out.push(path);
                    }
                } else {
                    excluded_matches += 1;
                }
            }
        }
        ForceIncludeResult {
            paths: out,
            unmatched_patterns: unmatched,
            excluded_matches,
        }
    }

    fn collect_matching_files(
        &self,
        root: &Path,
        dir: &Path,
        glob: &GlobSet,
        seen: &mut std::collections::HashSet<PathBuf>,
        out: &mut Vec<PathBuf>,
    ) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        let mut excluded = 0_usize;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name == ".git" || name == "target" {
                continue;
            }
            if path.is_dir() {
                excluded += self.collect_matching_files(root, &path, glob, seen, out);
                continue;
            }
            if !path.is_file() {
                continue;
            }
            let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            if glob.is_match(&rel) {
                if self.allows(&rel) {
                    if seen.insert(rel.clone()) {
                        out.push(rel);
                    }
                } else {
                    excluded += 1;
                }
            }
        }
        excluded
    }
}

#[derive(Debug, Default)]
pub(crate) struct ForceIncludeResult {
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) unmatched_patterns: Vec<String>,
    pub(crate) excluded_matches: usize,
}

#[derive(Debug, Default)]
pub(crate) struct ScopeFilterReport {
    pub(crate) include_patterns: Vec<String>,
    pub(crate) exclude_patterns: Vec<String>,
    pub(crate) diff_files_excluded: usize,
    pub(crate) scoped_files_excluded: usize,
    pub(crate) impact_findings_excluded: usize,
    pub(crate) include_paths_excluded: usize,
    pub(crate) include_patterns_unmatched: Vec<String>,
}

impl ScopeFilterReport {
    pub(crate) fn new(filters: &UserPathFilters) -> Self {
        Self {
            include_patterns: filters.include_paths.clone(),
            exclude_patterns: filters.exclude_paths.clone(),
            ..Self::default()
        }
    }

    pub(crate) fn render(&self) -> Option<String> {
        if self.include_patterns.is_empty() && self.exclude_patterns.is_empty() {
            return None;
        }
        let mut out = String::new();
        if !self.include_patterns.is_empty() {
            out.push_str(&format!(
                "- Include patterns: `{}`\n",
                self.include_patterns.join("`, `")
            ));
        }
        if !self.exclude_patterns.is_empty() {
            out.push_str(&format!(
                "- Exclude patterns: `{}`\n",
                self.exclude_patterns.join("`, `")
            ));
        }

        let total_excluded = self.diff_files_excluded
            + self.scoped_files_excluded
            + self.impact_findings_excluded
            + self.include_paths_excluded;
        if total_excluded > 0 {
            out.push_str(&format!(
                "- Excluded by `--exclude-path`: {total_excluded} candidate(s)"
            ));
            let details = [
                ("diff", self.diff_files_excluded),
                ("scoped", self.scoped_files_excluded),
                ("impact", self.impact_findings_excluded),
                ("include", self.include_paths_excluded),
            ]
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .map(|(label, count)| format!("{label}:{count}"))
            .collect::<Vec<_>>();
            if !details.is_empty() {
                out.push_str(&format!(" ({})", details.join(", ")));
            }
            out.push('\n');
        }
        if !self.include_patterns_unmatched.is_empty() {
            out.push_str(&format!(
                "- Include patterns with no included files: `{}`\n",
                self.include_patterns_unmatched.join("`, `")
            ));
        }

        Some(out)
    }
}

fn is_glob_pattern(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?') || pattern.contains('[') || pattern.contains('{')
}

fn build_globset(patterns: &[String]) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(pattern)
            .map_err(|e| Error::Glob(format!("invalid glob `{pattern}`: {e}")))?;
        builder.add(glob);
    }
    builder
        .build()
        .map(Some)
        .map_err(|e| Error::Glob(format!("globset: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_path_filters_exclude_diff_files() {
        let filters = UserPathFilters::new(&[], &["**/secret.rs".to_string()]).unwrap();
        let diff = Diff {
            range: None,
            files: vec![
                crate::collect::FileDiff {
                    path: std::path::PathBuf::from("src/lib.rs"),
                    old_path: None,
                    status: crate::collect::FileStatus::Modified,
                    hunks: Vec::new(),
                    binary: false,
                },
                crate::collect::FileDiff {
                    path: std::path::PathBuf::from("src/secret.rs"),
                    old_path: None,
                    status: crate::collect::FileStatus::Modified,
                    hunks: Vec::new(),
                    binary: false,
                },
            ],
        };

        let filtered = filters.filter_diff(diff);

        assert_eq!(filtered.files.len(), 1);
        assert_eq!(
            filtered.files[0].path,
            std::path::PathBuf::from("src/lib.rs")
        );
    }

    #[test]
    fn include_paths_force_scope_unless_excluded() {
        let filters = UserPathFilters::new(
            &["src/lib.rs".to_string(), "src/secret.rs".to_string()],
            &["**/secret.rs".to_string()],
        )
        .unwrap();

        assert_eq!(
            filters.force_include_paths(Path::new(".")).paths,
            vec![std::path::PathBuf::from("src/lib.rs")]
        );
    }

    #[test]
    fn include_paths_expand_globs_from_root() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/lib.rs"), "").unwrap();
        std::fs::write(tmp.path().join("src/secret.rs"), "").unwrap();
        let filters =
            UserPathFilters::new(&["src/*.rs".to_string()], &["**/secret.rs".to_string()]).unwrap();

        assert_eq!(
            filters.force_include_paths(tmp.path()).paths,
            vec![std::path::PathBuf::from("src/lib.rs")]
        );
    }

    #[test]
    fn scope_filter_report_surfaces_excluded_candidates() {
        let filters =
            UserPathFilters::new(&["src/*.rs".to_string()], &["**/secret.rs".to_string()]).unwrap();
        let mut report = ScopeFilterReport::new(&filters);
        report.diff_files_excluded = 1;
        report.include_paths_excluded = 1;
        report.include_patterns_unmatched = vec!["missing/*.rs".to_string()];

        let rendered = report.render().unwrap();

        assert!(rendered.contains("Exclude patterns"));
        assert!(rendered.contains("Excluded by `--exclude-path`: 2 candidate(s)"));
        assert!(rendered.contains("diff:1"));
        assert!(rendered.contains("include:1"));
        assert!(rendered.contains("missing/*.rs"));
    }
}
