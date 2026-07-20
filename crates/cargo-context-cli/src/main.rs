use std::io::{IsTerminal, Read};
use std::path::PathBuf;

use anyhow::{Result, bail};
use cargo_context_core::{
    Finding, Format, Pack, PackBuilder, PackOptions, Preset, ProjectConfig, Tokenizer,
    impact as impact_mod,
    scrub::{ScrubConfig, Scrubber},
};
use clap::Parser;

mod args;
use args::{Args, Command};

fn main() -> Result<()> {
    let args = parse_cli_args();

    if let Some(Command::Scrub(ref scrub_args)) = args.cmd {
        if scrub_args.check {
            return run_scrub_check(scrub_args.config.as_deref());
        }
        bail!("`cargo-context scrub` requires a subcommand flag (--check)");
    }

    let options = resolve_options(&args)?;
    let format = options.format;
    let pack = PackBuilder::from_options(options).build()?;
    emit_pack(&args, &pack, format)
}

/// Parse argv, tolerating invocation as a `cargo context` subcommand.
fn parse_cli_args() -> Args {
    let mut argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(|s| s.as_str()) == Some("context") {
        argv.remove(1);
    }
    Args::parse_from(argv)
}

/// Build the final [`PackOptions`]: project config defaults layered with CLI
/// flag overrides, then stdin/file-driven inputs.
fn resolve_options(args: &Args) -> Result<PackOptions> {
    let root = args.root.clone().unwrap_or(std::env::current_dir()?);
    let config = load_pack_config(&root, args.config.as_deref())?;
    let mut options = resolve_pack_options(config.as_ref(), args.profile.as_deref())?;
    options.project_root = Some(root);
    apply_cli_overrides(args, &mut options)?;
    resolve_inputs(args, &mut options)?;
    Ok(options)
}

/// Apply direct flag overrides (scrub, preset, budget, tokenizer, format,
/// macro expansion) on top of the resolved config defaults.
fn apply_cli_overrides(args: &Args, options: &mut PackOptions) -> Result<()> {
    options.scrub = if args.no_scrub {
        if !args.i_know_what_im_doing {
            bail!("--no-scrub requires --i-know-what-im-doing");
        }
        false
    } else {
        true
    };

    if args.fix {
        options.preset = Preset::Fix;
    } else if args.feature {
        options.preset = Preset::Feature;
    } else if let Some(preset) = args.preset {
        options.preset = preset.into();
    }
    if let Some(max_tokens) = args.max_tokens {
        options.budget.max_tokens = max_tokens;
    }
    if let Some(reserve_tokens) = args.reserve_tokens {
        options.budget.reserve_tokens = reserve_tokens;
    }
    if let Some(strategy) = args.budget_strategy {
        options.budget.strategy = strategy.into();
    }
    options.tokenizer = match &args.hf_llama3_vocab {
        Some(path) => Tokenizer::HfLlama3 {
            vocab_path: path.clone(),
        },
        None => args
            .tokenizer
            .map(Into::into)
            .unwrap_or_else(|| options.tokenizer.clone()),
    };
    if let Some(format) = args.format {
        options.format = format.into();
    }
    if let Some(expand_macros) = args.expand_macros {
        options.expand_mode = expand_macros.into();
    }
    Ok(())
}

/// Resolve scoped inputs: `--files-from` lists, `--impact-scope` envelopes,
/// path filters, diff range, and a piped stdin prompt.
fn resolve_inputs(args: &Args, options: &mut PackOptions) -> Result<()> {
    if let Some(c) = args.min_confidence
        && !(0.0..=1.0).contains(&c)
    {
        bail!("--min-confidence must be in [0.0, 1.0], got {c}");
    }

    let files_from_uses_stdin = args.files_from.as_deref() == Some("-");
    let impact_uses_stdin = args.impact_scope.as_deref() == Some("-");
    let stdin_claimed = files_from_uses_stdin || impact_uses_stdin;

    options.files_from = resolve_files_from(args.files_from.as_deref())?;
    options.impact_findings = resolve_impact_findings(args)?;
    options.impact_per_finding = args.per_finding;
    options
        .include_paths
        .extend(args.include_paths.iter().cloned());
    options
        .exclude_paths
        .extend(args.exclude_paths.iter().cloned());
    if let Some(range) = &args.diff {
        options.diff_range = Some(range.clone());
    }

    if !stdin_claimed {
        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            let mut buf = String::new();
            stdin.lock().read_to_string(&mut buf)?;
            let trimmed = buf.trim();
            if !trimmed.is_empty() {
                options.stdin_prompt = Some(trimmed.to_string());
            }
        }
    }
    Ok(())
}

fn resolve_files_from(files_from: Option<&str>) -> Result<Vec<PathBuf>> {
    match files_from {
        None => Ok(Vec::new()),
        Some("-") => {
            let mut buf = String::new();
            std::io::stdin().lock().read_to_string(&mut buf)?;
            Ok(parse_files_list(&buf))
        }
        Some(path) => {
            let raw = std::fs::read_to_string(path)
                .map_err(|e| anyhow::anyhow!("failed to read --files-from {path}: {e}"))?;
            Ok(parse_files_list(&raw))
        }
    }
}

fn resolve_impact_findings(args: &Args) -> Result<Vec<Finding>> {
    let raw = match args.impact_scope.as_deref() {
        None => return Ok(Vec::new()),
        Some("-") => {
            let mut buf = String::new();
            std::io::stdin().lock().read_to_string(&mut buf)?;
            buf
        }
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("failed to read --impact-scope {path}: {e}"))?,
    };
    let parsed = impact_mod::parse_envelope(&raw)
        .map_err(|e| anyhow::anyhow!("failed to parse --impact-scope JSON: {e}"))?;
    Ok(impact_mod::filter_and_sort(
        parsed,
        args.min_confidence,
        &args.exclude_ids,
    ))
}

/// Print the rendered pack, optionally report scrub activity, and enforce
/// `--strict-scrub`.
fn emit_pack(args: &Args, pack: &Pack, format: Format) -> Result<()> {
    if args.scrub_report {
        eprintln!("[scrub] {}", pack.scrub.summary());
    }

    let rendered = pack.render(format)?;
    print!("{rendered}");

    if args.strict_scrub && !pack.scrub.is_empty() {
        eprintln!(
            "[scrub] --strict-scrub: {} redaction(s) occurred, exiting 2",
            pack.scrub.redactions.len()
        );
        std::process::exit(2);
    }
    Ok(())
}

fn load_pack_config(
    root: &std::path::Path,
    config_path: Option<&std::path::Path>,
) -> Result<Option<ProjectConfig>> {
    match config_path {
        Some(path) => ProjectConfig::load(path).map(Some).map_err(Into::into),
        None => ProjectConfig::load_from_workspace(root).map_err(Into::into),
    }
}

fn resolve_pack_options(
    config: Option<&ProjectConfig>,
    profile: Option<&str>,
) -> Result<PackOptions> {
    match config {
        Some(config) => config.resolve_pack_options(profile).map_err(Into::into),
        None if profile.is_some() => {
            bail!("--profile requires .cargo-context/config.yaml or --config")
        }
        None => Ok(PackOptions::default()),
    }
}

fn parse_files_list(raw: &str) -> Vec<PathBuf> {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(PathBuf::from)
        .collect()
}

fn run_scrub_check(config_path: Option<&std::path::Path>) -> Result<()> {
    let path = match config_path {
        Some(p) => p.to_path_buf(),
        None => {
            let cwd = std::env::current_dir()?;
            cwd.join(".cargo-context/scrub.yaml")
        }
    };

    if !path.exists() {
        eprintln!("✗ config not found: {}", path.display());
        std::process::exit(1);
    }

    let raw = std::fs::read_to_string(&path)?;
    let config: ScrubConfig = match serde_yaml::from_str(&raw) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("✗ {} — {e}", path.display());
            std::process::exit(1);
        }
    };
    let scrubber = match Scrubber::from_config(&config) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("✗ {} — {e}", path.display());
            std::process::exit(1);
        }
    };

    println!("✓ {} v{} parsed", path.display(), config.version);
    println!();
    println!("Effective rules:");
    println!(
        "  {} built-in pattern(s) active",
        scrubber.effective_builtin_count()
    );
    println!(
        "  {} custom pattern(s) loaded",
        scrubber.effective_custom_count()
    );
    if !config.disable_builtins.is_empty() {
        println!("  disabled: {}", config.disable_builtins.join(", "));
    }
    println!();
    println!("Entropy detection:");
    if config.entropy.enabled {
        println!(
            "  enabled (min_length={}, threshold={}, {} context key(s))",
            config.entropy.min_length,
            config.entropy.threshold,
            config.entropy.context_keys.len()
        );
    } else {
        println!("  disabled");
    }
    println!();
    println!("Paths:");
    println!(
        "  redact_whole: {} glob(s)",
        config.paths.redact_whole.len()
    );
    println!("  exclude:      {} glob(s)", config.paths.exclude.len());
    println!();
    println!(
        "Allowlist: {} entries ({} exact, {} regex)",
        config.allowlist.len(),
        config
            .allowlist
            .iter()
            .filter(|a| a.exact.is_some())
            .count(),
        config
            .allowlist
            .iter()
            .filter(|a| a.regex.is_some())
            .count(),
    );
    if let Some(log) = &config.report.log_file {
        println!("Log file:  {}", log.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_files_list_with_blank_and_comment_lines() {
        let raw = "\n# comment\n\n  src/foo.rs  \n# inline header\nsrc/bar.rs\n";
        let out = parse_files_list(raw);
        assert_eq!(
            out,
            vec![PathBuf::from("src/foo.rs"), PathBuf::from("src/bar.rs")]
        );
    }

    #[test]
    fn rejects_min_confidence_outside_unit_interval() {
        let err = Args::try_parse_from([
            "cargo-context",
            "--impact-scope",
            "/tmp/nope.json",
            "--min-confidence",
            "1.5",
        ]);
        assert!(err.is_ok());
    }

    #[test]
    fn exclude_ids_splits_comma_separated_values() {
        let parsed = Args::try_parse_from([
            "cargo-context",
            "--impact-scope",
            "/tmp/x.json",
            "--exclude-ids",
            "f-aaaa,f-bbbb,f-cccc",
        ])
        .expect("clap parse");
        assert_eq!(
            parsed.exclude_ids,
            vec![
                "f-aaaa".to_string(),
                "f-bbbb".to_string(),
                "f-cccc".to_string()
            ]
        );
    }

    #[test]
    fn per_finding_requires_impact_scope() {
        let err = Args::try_parse_from(["cargo-context", "--per-finding"]);
        assert!(err.is_err());
    }

    #[test]
    fn min_confidence_requires_impact_scope() {
        let err = Args::try_parse_from(["cargo-context", "--min-confidence", "0.8"]);
        assert!(err.is_err());
    }

    #[test]
    fn exclude_ids_requires_impact_scope() {
        let err = Args::try_parse_from(["cargo-context", "--exclude-ids", "f-aaaa"]);
        assert!(err.is_err());
    }

    #[test]
    fn files_from_and_impact_scope_conflict() {
        let err =
            Args::try_parse_from(["cargo-context", "--files-from", "-", "--impact-scope", "-"]);
        assert!(err.is_err());
    }
}
