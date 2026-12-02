//! Findings artifact: triage JSON + resolve line anchors + post GitHub PR review.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::agent_runner::ProbePrSummary;
use crate::eval::EvalReport;
use crate::gh::{gh_output_retry, is_transient};
use crate::mdterm::{term_cols, wrap_indent};
use crate::pack::PackReport;
use crate::paths::{temp_artifact_path, write_json_pretty};
use crate::scan::{normalize_severity, Finding as ScanFinding, ScanReport};

pub const AI_AGENT_TAG: &str = "[AI Agent]";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindingsReport {
    pub version: u32,
    pub repo: String,
    pub mode: String,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub head_oid: String,
    pub base_ref: String,
    pub eval_path: Option<String>,
    pub pack_path: Option<String>,
    pub scan_path: Option<String>,
    pub plan_path: Option<String>,
    pub review: ReviewMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_summary: Option<ProbePrSummary>,
    pub findings: Vec<TriageFinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewMeta {
    pub event: Option<String>,
    pub body: Option<String>,
    pub posted: bool,
    pub review_id: Option<u64>,
    pub html_url: Option<String>,
}

impl Default for ReviewMeta {
    fn default() -> Self {
        Self {
            event: None,
            body: None,
            posted: false,
            review_id: None,
            html_url: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TriageFinding {
    pub id: String,
    pub number: u32,
    pub severity: String,
    pub title: String,
    pub explanation: String,
    pub proposed_fix: String,
    pub fix_options: Vec<String>,
    pub chosen_option: Option<String>,
    pub include: Option<bool>,
    pub source: String,
    pub paths: Vec<String>,
    pub anchor: Anchor,
    pub comment_body: Option<String>,
    pub status: String,
    pub fail_reason: Option<String>,
    /// Optional substring to locate line when number is wrong.
    #[serde(default)]
    pub needle: Option<String>,
    /// Triage-time Q&A history, oldest first.
    #[serde(default)]
    pub ask_log: Vec<AskExchange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskExchange {
    pub question: String,
    pub answer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Anchor {
    pub path: Option<String>,
    pub side: String,
    pub start_line: Option<u32>,
    pub line: Option<u32>,
    pub line_resolved: bool,
    pub line_text: Option<String>,
    pub in_diff: Option<bool>,
}

impl Default for Anchor {
    fn default() -> Self {
        Self {
            path: None,
            side: "RIGHT".into(),
            start_line: None,
            line: None,
            line_resolved: false,
            line_text: None,
            in_diff: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FindingsInitInput {
    pub cwd: PathBuf,
    pub scan_path: PathBuf,
    pub eval_path: Option<PathBuf>,
    pub pack_path: Option<PathBuf>,
    pub plan_path: Option<PathBuf>,
    pub pr: Option<String>,
    pub pr_summary: Option<ProbePrSummary>,
}

pub fn run_findings_init(input: FindingsInitInput) -> Result<(FindingsReport, PathBuf)> {
    let scan: ScanReport = read_json(&input.scan_path)?;
    let eval: Option<EvalReport> = if let Some(p) = &input.eval_path {
        Some(read_json(p)?)
    } else if let Some(p) = &scan.eval_path {
        let path = Path::new(p);
        if path.exists() {
            Some(read_json(path)?)
        } else {
            None
        }
    } else {
        None
    };

    let head_oid = eval
        .as_ref()
        .map(|e| e.head.clone())
        .unwrap_or_else(|| "HEAD".into());
    let base_ref = eval.as_ref().map(|e| e.base.clone()).unwrap_or_default();
    let repo = eval
        .as_ref()
        .map(|e| e.repo.clone())
        .unwrap_or_else(|| scan.repo.clone());
    let mode = eval
        .as_ref()
        .map(|e| e.mode.clone())
        .unwrap_or_else(|| "local".into());

    let (pr_number, pr_url, head_from_pr) = resolve_pr(&input.cwd, input.pr.as_deref())?;
    let head_oid = head_from_pr.unwrap_or(head_oid);
    // Resolve symbolic HEAD to oid when needed
    let head_oid = resolve_oid(&input.cwd, &head_oid)?;

    let findings: Vec<TriageFinding> = scan
        .findings
        .iter()
        .enumerate()
        .map(|(i, f)| scan_to_triage(f, i + 1))
        .collect();

    let report = FindingsReport {
        version: 1,
        repo: normalize_repo_name(&repo, &input.cwd)?,
        mode: if pr_number.is_some() {
            "pr".into()
        } else {
            mode
        },
        pr_number,
        pr_url,
        head_oid,
        base_ref,
        eval_path: input
            .eval_path
            .map(|p| p.display().to_string())
            .or(scan.eval_path.clone()),
        pack_path: input
            .pack_path
            .map(|p| p.display().to_string())
            .or(scan.pack_path.clone()),
        scan_path: Some(input.scan_path.display().to_string()),
        plan_path: input.plan_path.map(|p| p.display().to_string()),
        review: ReviewMeta::default(),
        pr_summary: input.pr_summary,
        findings,
    };

    let out = temp_artifact_path(&report.repo, &scan.branch, "findings");
    write_json_pretty(&out, &report)?;
    Ok((report, out))
}

/// Enforce the fix-options invariant: a finding shows either a single "Post" (no
/// options) or 2+ real alternatives — never a lone A) option. A single option is
/// promoted into `proposed_fix` when that slot is empty, then options are cleared.
fn normalize_fix_options(proposed_fix: &mut String, opts: &mut Vec<String>) {
    if opts.len() < 2 {
        if opts.len() == 1 && proposed_fix.trim().is_empty() {
            *proposed_fix = opts[0].clone();
        }
        opts.clear();
    }
}

fn scan_to_triage(f: &ScanFinding, number: usize) -> TriageFinding {
    let path = f.paths.first().cloned();
    let line = f.line.filter(|&l| l > 0);
    let mut proposed_fix = f.proposed_fix.clone();
    let mut fix_options = f.fix_options.clone();
    normalize_fix_options(&mut proposed_fix, &mut fix_options);
    TriageFinding {
        id: format!("F{number}"),
        number: number as u32,
        severity: normalize_severity(&f.severity),
        title: f.title.clone(),
        explanation: f.explanation.clone(),
        proposed_fix,
        fix_options,
        chosen_option: None,
        include: None,
        source: if f.source.starts_with("scan.") {
            "scan".into()
        } else {
            f.source.clone()
        },
        paths: f.paths.clone(),
        anchor: Anchor {
            path,
            side: "RIGHT".into(),
            start_line: f.start_line.filter(|&l| l > 0).or(line),
            line,
            line_resolved: false,
            line_text: None,
            in_diff: None,
        },
        comment_body: None,
        status: "pending".into(),
        fail_reason: None,
        needle: None,
        ask_log: Vec::new(),
    }
}

/// Append curated AI findings into an existing findings report and rewrite IDs.
pub fn merge_ai_findings(
    findings_path: &Path,
    ai: &[crate::agent_runner::AgentFinding],
) -> Result<(FindingsReport, PathBuf)> {
    let mut report: FindingsReport = read_json(findings_path)?;
    let mut next = report.findings.len() + 1;
    for a in ai {
        report.findings.push(agent_to_triage(a, next));
        next += 1;
    }
    renumber(&mut report);
    write_json_pretty(findings_path, &report)?;
    Ok((report, findings_path.to_path_buf()))
}

/// Promote anchored `pr_summary.bad_points` into triage findings.
/// Skips unanchored concerns and items already covered by an existing finding
/// (same path + nearby line + similar title/text). `review_limits` stay display-only.
pub fn promote_summary_concerns(findings_path: &Path) -> Result<(FindingsReport, PathBuf)> {
    let mut report: FindingsReport = read_json(findings_path)?;
    let Some(summary) = report.pr_summary.clone() else {
        return Ok((report, findings_path.to_path_buf()));
    };

    let mut added = 0u32;
    let mut skipped_unanchored = 0u32;
    for c in &summary.bad_points {
        if !c.is_actionable() {
            skipped_unanchored += 1;
            continue;
        }
        if concern_covered_by_existing(&report.findings, c) {
            continue;
        }
        let next = report.findings.len() + 1;
        report.findings.push(concern_to_triage(c, next));
        added += 1;
    }

    if added > 0 {
        renumber(&mut report);
        write_json_pretty(findings_path, &report)?;
        eprintln!("scrutiny: promoted {added} summary concern(s) → findings");
    }
    if skipped_unanchored > 0 {
        eprintln!(
            "scrutiny: warn: {skipped_unanchored} summary concern(s) lack path+line — not promoted (use review_limits for pack caveats)"
        );
    }
    Ok((report, findings_path.to_path_buf()))
}

fn concern_title(c: &crate::agent_runner::SummaryConcern) -> String {
    if let Some(t) = c.title.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return t.to_string();
    }
    let first = c.text.lines().next().unwrap_or(c.text.as_str()).trim();
    if first.chars().count() <= 72 {
        first.to_string()
    } else {
        let truncated: String = first.chars().take(69).collect();
        format!("{truncated}…")
    }
}

fn concern_to_triage(c: &crate::agent_runner::SummaryConcern, number: usize) -> TriageFinding {
    let path = c
        .path
        .as_ref()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    let line = c.line.filter(|&l| l > 0);
    let severity = normalize_severity(c.severity.as_deref().unwrap_or("suggestion"));
    let proposed_fix = c.proposed_fix.clone().unwrap_or_default();
    TriageFinding {
        id: format!("F{number}"),
        number: number as u32,
        severity,
        title: concern_title(c),
        explanation: c.text.clone(),
        proposed_fix,
        fix_options: Vec::new(),
        chosen_option: None,
        include: None,
        source: "ai.summary".into(),
        paths: path.iter().cloned().collect(),
        anchor: Anchor {
            path: path.clone(),
            side: "RIGHT".into(),
            start_line: line,
            line,
            line_resolved: false,
            line_text: None,
            in_diff: None,
        },
        comment_body: None,
        status: "pending".into(),
        fail_reason: None,
        needle: None,
        ask_log: Vec::new(),
    }
}

fn concern_covered_by_existing(
    findings: &[TriageFinding],
    c: &crate::agent_runner::SummaryConcern,
) -> bool {
    let Some(cpath) = c.path.as_ref().map(|p| p.trim()).filter(|p| !p.is_empty()) else {
        return false;
    };
    let Some(cline) = c.line.filter(|&l| l > 0) else {
        return false;
    };
    let ctitle = concern_title(c);
    let ctext_norm = normalize_concern_text(&c.text);
    for f in findings {
        let Some(fpath) = f
            .anchor
            .path
            .as_deref()
            .or(f.paths.first().map(|s| s.as_str()))
        else {
            continue;
        };
        if fpath != cpath {
            continue;
        }
        let Some(fline) = f.anchor.line.filter(|&l| l > 0) else {
            continue;
        };
        if fline.abs_diff(cline) > 2 {
            continue;
        }
        if titles_overlap(&f.title, &ctitle)
            || texts_overlap(&f.explanation, &ctext_norm)
            || texts_overlap(&f.title, &ctext_norm)
        {
            return true;
        }
    }
    false
}

fn normalize_concern_text(s: &str) -> String {
    s.to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn titles_overlap(a: &str, b: &str) -> bool {
    let na = normalize_concern_text(a);
    let nb = normalize_concern_text(b);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    na == nb || na.contains(&nb) || nb.contains(&na)
}

fn texts_overlap(haystack: &str, needle_norm: &str) -> bool {
    if needle_norm.is_empty() {
        return false;
    }
    let h = normalize_concern_text(haystack);
    if h.is_empty() {
        return false;
    }
    h == needle_norm || h.contains(needle_norm) || needle_norm.contains(&h)
}

fn agent_to_triage(a: &crate::agent_runner::AgentFinding, number: usize) -> TriageFinding {
    let path = {
        let p = a.path.trim();
        if p.is_empty() {
            None
        } else {
            Some(p.to_string())
        }
    };
    let line = if a.line > 0 { Some(a.line) } else { None };
    let start_line = a.start_line.filter(|&l| l > 0).or(line);
    let mut proposed_fix = a.proposed_fix.clone();
    let mut fix_options = a.fix_options.clone();
    normalize_fix_options(&mut proposed_fix, &mut fix_options);
    TriageFinding {
        id: format!("F{number}"),
        number: number as u32,
        severity: normalize_severity(&a.severity),
        title: a.title.clone(),
        explanation: a.explanation.clone(),
        proposed_fix,
        fix_options,
        chosen_option: None,
        include: None,
        source: format!("ai.{}", a.source_role),
        paths: path.iter().cloned().collect(),
        anchor: Anchor {
            path: path.clone(),
            side: "RIGHT".into(),
            start_line,
            line,
            line_resolved: false,
            line_text: None,
            in_diff: None,
        },
        comment_body: None,
        status: "pending".into(),
        fail_reason: None,
        needle: None,
        ask_log: Vec::new(),
    }
}

/// Best-effort attach PR metadata onto a findings report (for --from-report resume).
pub fn attach_pr_to_findings(
    findings_path: &Path,
    cwd: &Path,
    pr: Option<&str>,
) -> Result<FindingsReport> {
    let mut report: FindingsReport = read_json(findings_path)?;
    if report.pr_number.is_some() {
        return Ok(report);
    }
    let (pr_number, pr_url, head_from_pr) = resolve_pr(cwd, pr)?;
    if let Some(n) = pr_number {
        report.pr_number = Some(n);
        report.pr_url = pr_url;
        report.mode = "pr".into();
        if let Some(h) = head_from_pr {
            report.head_oid = resolve_oid(cwd, &h)?;
        }
        write_json_pretty(findings_path, &report)?;
    }
    Ok(report)
}

/// Prompt for PR number/URL when missing (interactive). Writes findings JSON if provided.
pub fn prompt_pr_if_missing(findings_path: &Path, cwd: &Path) -> Result<FindingsReport> {
    use std::io::{self, Write};
    let report = attach_pr_to_findings(findings_path, cwd, None)?;
    if report.pr_number.is_some() {
        return Ok(report);
    }
    eprint!("No PR linked. Enter PR number/URL (empty = skip post): ");
    let _ = io::stderr().flush();
    let mut line = String::new();
    io::stdin().read_line(&mut line).context("read PR")?;
    let pr = line.trim();
    if pr.is_empty() {
        return Ok(report);
    }
    attach_pr_to_findings(findings_path, cwd, Some(pr))
}

/// Findings shell with zero scan findings (resume from AI report without `--scan`).
pub fn run_findings_init_empty(cwd: &Path, pr: Option<&str>) -> Result<(FindingsReport, PathBuf)> {
    let repo_ctx = crate::git::discover_repo(cwd)?;
    let (pr_number, pr_url, head_from_pr) = resolve_pr(cwd, pr)?;
    let head_oid = resolve_oid(cwd, head_from_pr.as_deref().unwrap_or("HEAD"))?;
    let repo = normalize_repo_name(&repo_ctx.repo_slug, cwd)?;

    let report = FindingsReport {
        version: 1,
        repo: repo.clone(),
        mode: if pr_number.is_some() {
            "pr".into()
        } else {
            "local".into()
        },
        pr_number,
        pr_url,
        head_oid,
        base_ref: String::new(),
        eval_path: None,
        pack_path: None,
        scan_path: None,
        plan_path: None,
        review: ReviewMeta::default(),
        pr_summary: None,
        findings: Vec::new(),
    };

    let out = temp_artifact_path(&repo, &repo_ctx.branch, "findings");
    write_json_pretty(&out, &report)?;
    Ok((report, out))
}

fn renumber(report: &mut FindingsReport) {
    for (i, f) in report.findings.iter_mut().enumerate() {
        let n = (i + 1) as u32;
        f.number = n;
        f.id = format!("F{n}");
    }
}

/// Builds rich context for the ask-agent: finding metadata, anchor facts,
/// file unified diff (from pack), head code window, and sibling finding titles.
fn build_ask_context(
    f: &TriageFinding,
    cwd: Option<&Path>,
    head_oid: &str,
    all_findings: &[TriageFinding],
    loaded_pack: Option<&PackReport>,
) -> String {
    let mut ctx = String::new();

    ctx.push_str(&format!(
        "Finding {} [{}]\nTitle: {}\nWhy: {}\nFix: {}\nOptions: {:?}\n",
        f.id, f.severity, f.title, f.explanation, f.proposed_fix, f.fix_options
    ));

    ctx.push_str(&format!(
        "\nAnchor:\n  path: {:?}\n  line: {:?}\n  side: {}\n  line_text: {:?}\n  in_diff: {:?}\n",
        f.anchor.path, f.anchor.line, f.anchor.side, f.anchor.line_text, f.anchor.in_diff
    ));
    if let Some(fr) = &f.fail_reason {
        ctx.push_str(&format!("  note: {fr}\n"));
    }

    // Unified diff for the file (from pack)
    if let (Some(pack), Some(path)) = (loaded_pack, f.anchor.path.as_deref()) {
        if let Some(slice) = pack.slices.iter().find(|s| s.path == path) {
            if !slice.unified_diff.is_empty() {
                ctx.push_str(&format!(
                    "\nDiff for `{path}`:\n```diff\n{}\n```\n",
                    slice.unified_diff
                ));
            }
        }
    }

    // Head code window ±15 lines around anchor.line
    if let (Some(cwd), Some(path), Some(line)) = (
        cwd,
        f.anchor.path.as_deref(),
        f.anchor.line.filter(|&l| l > 0),
    ) {
        if let Ok(text) = git_show_file(cwd, head_oid, path) {
            let file_lines: Vec<&str> = text.lines().collect();
            if !file_lines.is_empty() {
                let idx = (line as usize).saturating_sub(1);
                if idx < file_lines.len() {
                    let start = idx.saturating_sub(15);
                    let end = (idx + 16).min(file_lines.len());
                    ctx.push_str(&format!(
                        "\n`{path}` lines {}-{} (> = anchor):\n```\n",
                        start + 1,
                        end
                    ));
                    for (i, l) in file_lines[start..end].iter().enumerate() {
                        let n = (start + i + 1) as u32;
                        let mark = if n == line { ">" } else { " " };
                        ctx.push_str(&format!("{mark}{n:>4} | {l}\n"));
                    }
                    ctx.push_str("```\n");
                }
            }
        }
    }

    // Sibling finding titles for cross-reference questions
    let siblings: Vec<String> = all_findings
        .iter()
        .filter(|s| s.id != f.id)
        .map(|s| format!("{} [{}]: {}", s.id, s.severity, s.title))
        .collect();
    if !siblings.is_empty() {
        ctx.push_str("\nOther findings:\n");
        for s in &siblings {
            ctx.push_str(&format!("  - {s}\n"));
        }
    }

    ctx
}

/// Optional ask hooks for triage (agent clarify before Post/Ignore).
pub struct TriageAskCtx<'a> {
    pub client: Option<&'a crate::runtime::DetectedClient>,
    pub model: &'a str,
    pub client_override: Option<String>,
    pub pack_hint: &'a str,
}

/// One finding triage decision (menu or line fallback).
enum TriagePick {
    Post,
    Option(usize),
    Ignore,
    Ask(String),
    Custom(String),
}

/// Print PR overview from the dedicated summary agent (before findings triage).
pub fn print_pr_summary(summary: &ProbePrSummary) {
    let color = want_color();
    let line = "───────────────────────────────────────────────────────────────";
    eprintln!();
    eprintln!(
        "{}{} PR OVERVIEW {}{}",
        style_bold(),
        if color { "\x1b[35m" } else { "" }, // magenta
        style_reset(),
        style_bold()
    );
    eprintln!("{line}{}", style_reset());
    if !summary.purpose.is_empty() {
        eprintln!(
            "\n{}{}What it does{}\n",
            style_bold(),
            if color { "\x1b[36m" } else { "" }, // cyan
            style_reset()
        );
        for l in summary.purpose.lines() {
            eprintln!("  {l}");
        }
    }
    if !summary.architecture.is_empty() {
        eprintln!(
            "\n{}{}Architecture{}\n",
            style_bold(),
            if color { "\x1b[34m" } else { "" }, // blue
            style_reset()
        );
        for l in summary.architecture.lines() {
            eprintln!("  {l}");
        }
    }
    if !summary.good_points.is_empty() {
        eprintln!(
            "\n{}{}Good points{}\n",
            style_bold(),
            if color { "\x1b[32m" } else { "" }, // green
            style_reset()
        );
        for p in &summary.good_points {
            eprintln!(
                "  {}•{} {p}",
                if color { "\x1b[32m" } else { "" },
                style_reset()
            );
        }
    }
    if !summary.bad_points.is_empty() {
        eprintln!(
            "\n{}{}Concerns{}\n",
            style_bold(),
            if color { "\x1b[33m" } else { "" }, // yellow
            style_reset()
        );
        for p in &summary.bad_points {
            let anchor = match (&p.path, p.line) {
                (Some(path), Some(line)) if !path.is_empty() && line > 0 => {
                    format!(" (`{path}:{line}`)")
                }
                _ => String::new(),
            };
            eprintln!(
                "  {}•{} {}{anchor}",
                if color { "\x1b[33m" } else { "" },
                style_reset(),
                p.text
            );
        }
    }
    if !summary.review_limits.is_empty() {
        eprintln!(
            "\n{}{}Review limits{}\n",
            style_bold(),
            if color { "\x1b[90m" } else { "" }, // dim
            style_reset()
        );
        for p in &summary.review_limits {
            eprintln!(
                "  {}•{} {p}",
                if color { "\x1b[90m" } else { "" },
                style_reset()
            );
        }
    }
    if !summary.diagram.trim().is_empty() {
        eprintln!(
            "\n{}{}Diagram{}\n",
            style_bold(),
            if color { "\x1b[36m" } else { "" },
            style_reset()
        );
        for l in summary.diagram.lines() {
            eprintln!("  {l}");
        }
    }
    if !summary.table.trim().is_empty() {
        eprintln!(
            "\n{}{}Table{}\n",
            style_bold(),
            if color { "\x1b[36m" } else { "" },
            style_reset()
        );
        for l in summary.table.lines() {
            eprintln!("  {l}");
        }
    }
    eprintln!("\n{line}\n");
}

/// Colorful severity tally printed once before interactive triage.
pub fn print_findings_dashboard(n_crit: u32, n_warn: u32, n_sug: u32) {
    let color = want_color();
    let total = n_crit + n_warn + n_sug;
    let bar = "═══════════════════════════════════════════════════════════════";
    eprintln!();
    eprintln!("{}{bar}{}", style_bold(), style_reset());
    eprintln!(
        "{}  Findings ready for triage — {} total{}",
        style_bold(),
        total,
        style_reset()
    );
    eprintln!();
    eprintln!(
        "  {}{:>3} critical{}    {}{:>3} warning{}    {}{:>3} suggestion{}",
        style_sev("critical", color),
        n_crit,
        style_reset(),
        style_sev("warning", color),
        n_warn,
        style_reset(),
        style_sev("suggestion", color),
        n_sug,
        style_reset(),
    );
    // Mini bars (count-proportional ticks, capped).
    let tick = |n: u32| -> String {
        let t = n.min(12) as usize;
        "█".repeat(t) + &"░".repeat(12usize.saturating_sub(t))
    };
    eprintln!(
        "  {}{}{}  {}{}{}  {}{}{}",
        style_sev("critical", color),
        tick(n_crit),
        style_reset(),
        style_sev("warning", color),
        tick(n_warn),
        style_reset(),
        style_sev("suggestion", color),
        tick(n_sug),
        style_reset(),
    );
    eprintln!("{}{bar}{}", style_bold(), style_reset());
    eprintln!(
        "{}Order: critical → warning → suggestion. ↑/↓ choose, Enter confirm.{}",
        style_dim(color),
        style_reset()
    );
    eprintln!();
}

/// Interactive triage: Post/Ignore/Ask per finding.
/// TTY: arrow-key menu (Ask is an explicit item — never free-text on same prompt).
/// Non-TTY: letter line; ask only via `ask <question>` or multi-word free text (never bare P/I/A…).
/// Order: critical → warning → suggestion, then renumber F1…
/// When `accept_suggested`, each finding takes menu default (first fix option, else Post).
fn on_changed_line(f: &TriageFinding) -> bool {
    f.anchor.in_diff == Some(true)
        && f.anchor.line_resolved
        && f.anchor.line.filter(|&l| l > 0).is_some()
}

/// Findings not yet checked (`in_diff` unset) stay visible. After resolve, only
/// an added or deleted line is reviewed.
fn triage_visible(f: &TriageFinding) -> bool {
    match f.anchor.in_diff {
        Some(_) => on_changed_line(f),
        None => true,
    }
}

pub fn run_findings_triage(
    findings_path: &Path,
    cwd: Option<&Path>,
    ask: Option<&mut TriageAskCtx<'_>>,
    accept_suggested: bool,
) -> Result<(FindingsReport, PathBuf)> {
    let mut ask = ask;
    if let Some(dir) = cwd {
        run_findings_resolve(findings_path, dir, false)?;
    }
    let mut report: FindingsReport = read_json(findings_path)?;
    if let Some(ref summary) = report.pr_summary {
        print_pr_summary(summary);
    }
    if report.findings.is_empty() {
        eprintln!("scrutiny findings-triage: no findings");
        return Ok((report, findings_path.to_path_buf()));
    }

    let mut dropped = 0u32;
    for f in &mut report.findings {
        if triage_visible(f) {
            continue;
        }
        dropped += 1;
        f.include = Some(false);
        f.status = "skipped".into();
        if f.fail_reason.is_none() {
            f.fail_reason = Some("not a changed line in the branch diff — not reviewed".into());
        }
    }
    if dropped > 0 {
        eprintln!("scrutiny findings-triage: {dropped} finding(s) not on a changed line — skipped");
    }
    if !report.findings.iter().any(triage_visible) {
        eprintln!("scrutiny findings-triage: no findings on changed lines");
        write_json_pretty(findings_path, &report)?;
        return Ok((report, findings_path.to_path_buf()));
    }

    report.findings.sort_by(|a, b| {
        severity_rank_triage(&a.severity)
            .cmp(&severity_rank_triage(&b.severity))
            .then_with(|| a.number.cmp(&b.number))
    });
    renumber(&mut report);

    let (n_crit, n_warn, n_sug) = {
        let mut c = 0u32;
        let mut w = 0u32;
        let mut s = 0u32;
        for f in report.findings.iter().filter(|f| triage_visible(f)) {
            match normalize_severity(&f.severity).as_str() {
                "critical" => c += 1,
                "warning" => w += 1,
                _ => s += 1,
            }
        }
        (c, w, s)
    };
    print_findings_dashboard(n_crit, n_warn, n_sug);

    let color = want_color();
    let mut last_sev = String::new();
    let mut resolved_client: Option<crate::runtime::DetectedClient> = None;
    let head_oid = report.head_oid.clone();
    let n = report.findings.len();

    // Load pack once so build_ask_context can embed the file diff inline.
    let loaded_pack: Option<PackReport> = {
        let path_str = report
            .pack_path
            .as_deref()
            .filter(|p| !p.is_empty())
            .or_else(|| {
                ask.as_ref()
                    .map(|ctx| ctx.pack_hint)
                    .filter(|p| !p.is_empty())
            });
        path_str.and_then(|p| read_json::<PackReport>(Path::new(p)).ok())
    };

    for idx in 0..n {
        if !triage_visible(&report.findings[idx]) {
            continue;
        }
        loop {
            let snapshot = report.findings.clone();
            let f = &mut report.findings[idx];
            let sev = normalize_severity(&f.severity);
            f.severity = sev.clone();
            if sev != last_sev {
                eprintln!();
                let (label, count) = match sev.as_str() {
                    "critical" => ("CRITICAL", n_crit),
                    "warning" => ("WARNING", n_warn),
                    _ => ("SUGGESTION", n_sug),
                };
                eprintln!(
                    "{}━━ {} ({} finding{}) ━━{}",
                    style_sev(&sev, color),
                    label,
                    count,
                    if count == 1 { "" } else { "s" },
                    style_reset()
                );
                last_sev = sev.clone();
            }

            // Progress so reviewer knows where they are in the queue.
            eprintln!("{}[{}/{}]{}", style_dim(color), idx + 1, n, style_reset());

            print_finding_block(f, cwd, &head_oid, &snapshot, color);

            let pick = if accept_suggested {
                eprintln!("  auto-accept — suggested decision");
                if f.fix_options.is_empty() {
                    TriagePick::Post
                } else {
                    TriagePick::Option(0)
                }
            } else {
                match prompt_finding_decision(f) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("  triage prompt failed: {e:#}");
                        continue;
                    }
                }
            };

            match pick {
                TriagePick::Ignore => {
                    f.include = Some(false);
                    f.status = "skipped".into();
                    break;
                }
                TriagePick::Post => {
                    f.include = Some(true);
                    f.comment_body = Some(format!(
                        "**{}**\n\n{}\n\n**Fix:** {}\n\n{}",
                        f.title, f.explanation, f.proposed_fix, AI_AGENT_TAG
                    ));
                    f.status = "ready".into();
                    break;
                }
                TriagePick::Option(opt_i) => {
                    let text = f.fix_options[opt_i].clone();
                    f.include = Some(true);
                    f.chosen_option = Some(text.clone());
                    f.comment_body = Some(format!(
                        "**{}**\n\n{}\n\n**Fix:** {}\n\n{}",
                        f.title, f.explanation, text, AI_AGENT_TAG
                    ));
                    f.status = "ready".into();
                    break;
                }
                TriagePick::Custom(comment) => {
                    f.include = Some(true);
                    f.comment_body = Some(comment);
                    f.status = "ready".into();
                    break;
                }
                TriagePick::Ask(question) => {
                    let Some(ask_ctx) = ask.as_mut() else {
                        eprintln!("  (ask not available here — pick Post / Ignore / option)");
                        continue;
                    };
                    let pack_hint = ask_ctx.pack_hint.to_string();
                    let model = ask_ctx.model.to_string();
                    let override_cli = ask_ctx.client_override.clone();
                    let client_ref = ask_ctx.client.cloned();

                    let client = if let Some(c) = client_ref {
                        c
                    } else if let Some(c) = resolved_client.clone() {
                        c
                    } else {
                        let cwd_path = cwd.unwrap_or_else(|| Path::new("."));
                        match resolve_ask_client(cwd_path, override_cli.as_deref()) {
                            Ok(c) => {
                                resolved_client = Some(c.clone());
                                c
                            }
                            Err(e) => {
                                eprintln!("  ask needs agent CLI: {e:#}");
                                continue;
                            }
                        }
                    };

                    let session_model = if model.is_empty() {
                        match client.client.as_str() {
                            "claude" => "sonnet",
                            "codex" => "o4-mini",
                            _ => "composer-2-fast",
                        }
                        .to_string()
                    } else {
                        model
                    };
                    let ask_cwd = cwd.unwrap_or_else(|| Path::new("."));
                    let ask_model = resolve_ask_model(ask_cwd, &client.client, &session_model);

                    let context = {
                        let mut c =
                            build_ask_context(f, cwd, &head_oid, &snapshot, loaded_pack.as_ref());
                        if !pack_hint.is_empty() {
                            c.push_str(&format!(
                                "\nPack JSON: {pack_hint} (Read for additional detail if needed)\n"
                            ));
                        }
                        c
                    };
                    let prompt = crate::agent_runner::build_ask_revise_prompt(&context, &question);
                    let out = crate::agent_runner::run_headless(
                        &client,
                        &ask_model,
                        ask_cwd,
                        &prompt,
                        crate::agent_runner::HeadlessKind::Ask,
                        &format!("ask-{}", f.id),
                        crate::timeouts::probe_ask(),
                    )?;
                    if out.code != 0 && !out.timed_out {
                        eprintln!("  ask agent failed: {}", out.stderr);
                        continue;
                    }
                    let answer = extract_ask_text(&out.stdout);
                    if answer.trim().is_empty() {
                        eprintln!("  ask empty: {}", out.stderr);
                        continue;
                    }
                    let (answer_text, changed) = apply_ask_revision(f, &question, &answer);
                    eprintln!();
                    eprintln!(
                        "{}",
                        wrap_indent(&answer_text, "  Answer: ", "          ", term_cols())
                    );
                    if changed {
                        eprintln!("  (updated — decide again for {})", f.id);
                    } else {
                        eprintln!("  (finding unchanged — decide again for {})", f.id);
                    }
                    // loop re-shows this finding only
                }
            }
        }
    }

    write_json_pretty(findings_path, &report)?;
    Ok((report, findings_path.to_path_buf()))
}

fn prompt_finding_decision(f: &TriageFinding) -> Result<TriagePick> {
    use std::io::{self, IsTerminal};
    if io::stdin().is_terminal() && io::stderr().is_terminal() {
        prompt_finding_decision_menu(f)
    } else {
        prompt_finding_decision_line(f)
    }
}

fn prompt_finding_decision_menu(f: &TriageFinding) -> Result<TriagePick> {
    use dialoguer::{theme::ColorfulTheme, Input, Select};

    let mut labels: Vec<String> = Vec::new();
    let mut kinds: Vec<&'static str> = Vec::new();
    let mut option_idxs: Vec<usize> = Vec::new();

    if f.fix_options.is_empty() {
        labels.push("Post".into());
        kinds.push("post");
        option_idxs.push(0);
    } else {
        // Select redraws by counting lines it wrote, so items must stay on one
        // line. Full option text is already printed above the menu.
        let label_max = term_cols().saturating_sub(8);
        for (i, opt) in f.fix_options.iter().enumerate() {
            labels.push(format!(
                "{}) {}",
                (b'A' + i as u8) as char,
                truncate(&opt.replace('\n', " "), label_max)
            ));
            kinds.push("option");
            option_idxs.push(i);
        }
    }
    labels.push("Ignore".into());
    kinds.push("ignore");
    option_idxs.push(0);
    labels.push("Ask a question…".into());
    kinds.push("ask");
    option_idxs.push(0);
    labels.push("Custom comment…".into());
    kinds.push("custom");
    option_idxs.push(0);

    let sel = Select::with_theme(&ColorfulTheme::default())
        .with_prompt("Decision")
        .items(&labels)
        .default(0)
        .interact()
        .context("triage menu")?;

    match kinds[sel] {
        "post" => Ok(TriagePick::Post),
        "option" => Ok(TriagePick::Option(option_idxs[sel])),
        "ignore" => Ok(TriagePick::Ignore),
        "ask" => {
            let q: String = Input::with_theme(&ColorfulTheme::default())
                .with_prompt("Your question")
                .allow_empty(false)
                .interact_text()
                .context("triage ask input")?;
            let q = q.trim().to_string();
            if q.is_empty() {
                bail!("empty question");
            }
            Ok(TriagePick::Ask(q))
        }
        "custom" => {
            let c: String = Input::with_theme(&ColorfulTheme::default())
                .with_prompt("Your comment (posted as-is)")
                .allow_empty(false)
                .interact_text()
                .context("triage custom input")?;
            let c = c.trim().to_string();
            if c.is_empty() {
                bail!("empty comment");
            }
            Ok(TriagePick::Custom(c))
        }
        _ => bail!("internal menu kind"),
    }
}

/// Non-TTY fallback: letters for actions; `ask <q>` or multi-word free text for ask.
/// Never treat single reserved letter (P/I/A…) as ask.
fn prompt_finding_decision_line(f: &TriageFinding) -> Result<TriagePick> {
    use std::io::{self, Write};

    eprintln!();
    if !f.fix_options.is_empty() {
        eprint!(
            "{}Option letter / I=Ignore / C=Custom / ask <question>:{} ",
            style_bold(),
            style_reset()
        );
    } else {
        eprint!(
            "{}P=Post / I=Ignore / C=Custom / ask <question>:{} ",
            style_bold(),
            style_reset()
        );
    }
    let _ = io::stderr().flush();
    let mut line_in = String::new();
    io::stdin()
        .read_line(&mut line_in)
        .context("read triage choice")?;
    let choice = line_in.trim();

    if choice.is_empty()
        || choice.eq_ignore_ascii_case("i")
        || choice.eq_ignore_ascii_case("ignore")
    {
        return Ok(TriagePick::Ignore);
    }

    // Custom: `C`, `custom`, or `custom <text>`.
    if let Some(rest) = choice
        .strip_prefix("custom ")
        .or_else(|| choice.strip_prefix("custom:"))
        .or_else(|| {
            if choice.eq_ignore_ascii_case("custom") || choice.eq_ignore_ascii_case("c") {
                Some("")
            } else {
                None
            }
        })
    {
        let rest = rest.trim();
        let comment = if rest.is_empty() {
            eprint!("  comment: ");
            let _ = io::stderr().flush();
            let mut c = String::new();
            io::stdin()
                .read_line(&mut c)
                .context("read custom comment")?;
            c.trim().to_string()
        } else {
            rest.to_string()
        };
        if comment.is_empty() {
            eprintln!("  empty comment — try again");
            return prompt_finding_decision_line(f);
        }
        return Ok(TriagePick::Custom(comment));
    }

    if !f.fix_options.is_empty() {
        if choice.len() == 1 {
            let c = choice.chars().next().unwrap().to_ascii_uppercase();
            if c >= 'A' && c < (b'A' + f.fix_options.len() as u8) as char {
                return Ok(TriagePick::Option((c as u8 - b'A') as usize));
            }
            if c == 'P' || c == 'Y' {
                eprintln!("  pick option letter A…, I=Ignore, C=Custom, or: ask <question>");
                return prompt_finding_decision_line(f);
            }
            eprintln!("  unknown letter — pick A…, I, C, or: ask <question>");
            return prompt_finding_decision_line(f);
        }
    } else if choice.eq_ignore_ascii_case("p")
        || choice.eq_ignore_ascii_case("post")
        || choice.eq_ignore_ascii_case("y")
    {
        return Ok(TriagePick::Post);
    }

    let question = if let Some(rest) = choice
        .strip_prefix("ask ")
        .or_else(|| choice.strip_prefix("ask:"))
        .or_else(|| {
            if choice.eq_ignore_ascii_case("ask") {
                Some("")
            } else {
                None
            }
        }) {
        let rest = rest.trim();
        if rest.is_empty() {
            eprint!("  question: ");
            let _ = io::stderr().flush();
            let mut q = String::new();
            io::stdin().read_line(&mut q).context("read ask question")?;
            q.trim().to_string()
        } else {
            rest.to_string()
        }
    } else if choice.len() > 1
        && !choice.eq_ignore_ascii_case("post")
        && !choice.eq_ignore_ascii_case("ignore")
    {
        choice.to_string()
    } else {
        eprintln!("  use P/I/C (or option letter), or: ask <question>");
        return prompt_finding_decision_line(f);
    };

    if question.is_empty() {
        eprintln!("  empty question — try again");
        return prompt_finding_decision_line(f);
    }
    Ok(TriagePick::Ask(question))
}

fn print_finding_block(
    f: &TriageFinding,
    cwd: Option<&Path>,
    head_oid: &str,
    snapshot: &[TriageFinding],
    color: bool,
) {
    let where_ = f
        .anchor
        .path
        .as_deref()
        .or(f.paths.first().map(|s| s.as_str()))
        .unwrap_or("?");
    let line = f.anchor.line.filter(|&l| l > 0);
    let loc = match line {
        Some(l) => format!("{where_}:{l}"),
        None if where_ != "?" => format!("{where_} (file)"),
        None => "(global)".into(),
    };
    let sev = normalize_severity(&f.severity);

    eprintln!();
    eprintln!(
        "{}{}{} [{}{}{}] {}{}{} (`{}{}{}`)",
        style_bold(),
        f.id,
        style_reset(),
        style_sev(&sev, color),
        sev,
        style_reset(),
        style_bold(),
        f.title,
        style_reset(),
        style_dim(color),
        loc,
        style_reset(),
    );
    let cols = term_cols();
    eprintln!(
        "{}",
        wrap_indent(&f.explanation, "  Why: ", "       ", cols)
    );
    if !f.fix_options.is_empty() {
        for (i, opt) in f.fix_options.iter().enumerate() {
            let letter = (b'A' + i as u8) as char;
            eprintln!(
                "{}",
                wrap_indent(opt, &format!("  {letter}) "), "     ", cols)
            );
        }
    } else {
        eprintln!(
            "{}",
            wrap_indent(&f.proposed_fix, "  Fix: ", "       ", cols)
        );
    }
    let snippet = snippet_for_finding(cwd, head_oid, f, snapshot);
    if !snippet.is_empty() {
        eprintln!("{}", style_dim(color));
        eprintln!("{snippet}");
        eprintln!("{}", style_reset());
    }
}

fn load_ask_config(cwd: &Path) -> Result<crate::config::Config> {
    let shipped = crate::config::find_shipped_default(
        &std::env::current_exe().unwrap_or_else(|_| cwd.to_path_buf()),
    );
    let cfg_path = crate::config::ensure_config(&shipped)?;
    crate::config::load_config_from(&cfg_path, Some(cwd))
}

fn resolve_ask_client(
    cwd: &Path,
    client_override: Option<&str>,
) -> Result<crate::runtime::DetectedClient> {
    let cfg = load_ask_config(cwd)?;
    crate::runtime::resolve_client(
        &cfg,
        crate::runtime::ResolveClientInput {
            cli_override: client_override.map(|s| s.to_string()),
            skip_prompt: true,
        },
    )
}

/// Session model with optional `[probe.agent_models] ask` / catch-all override.
fn resolve_ask_model(cwd: &Path, client: &str, session_model: &str) -> String {
    match load_ask_config(cwd) {
        Ok(cfg) => {
            let model = cfg.resolve_agent_model(client, "ask", session_model);
            if model != session_model {
                eprintln!("  ask model override `{model}` (session was `{session_model}`)");
            }
            model
        }
        Err(_) => session_model.to_string(),
    }
}

fn extract_ask_text(stdout: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(stdout) {
        if let Some(r) = v.get("result").and_then(|x| x.as_str()) {
            return r.to_string();
        }
    }
    stdout.trim().to_string()
}

/// Apply an ask agent's reply. Returns the answer text to show the reviewer and
/// whether the finding itself actually changed. An unchanged finding keeps its
/// prior decision state.
fn apply_ask_revision(f: &mut TriageFinding, question: &str, reply: &str) -> (String, bool) {
    let (answer, changed) = revise_from_reply(f, reply);
    f.ask_log.push(AskExchange {
        question: question.trim().to_string(),
        answer: answer.clone(),
    });
    if changed {
        f.chosen_option = None;
        f.include = None;
        f.comment_body = None;
        f.status = "pending".into();
    }
    (answer, changed)
}

fn revise_from_reply(f: &mut TriageFinding, reply: &str) -> (String, bool) {
    // Prefer JSON blob with an answer + optional revised fields
    let json_slice = extract_json_object(reply).unwrap_or(reply);
    if let Ok(v) = serde_json::from_str::<Value>(json_slice) {
        let answer = v
            .get("answer")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| reply.trim())
            .to_string();

        let before = (
            f.title.clone(),
            f.explanation.clone(),
            f.proposed_fix.clone(),
            f.fix_options.clone(),
            f.anchor.path.clone(),
            f.anchor.line,
        );

        if let Some(t) = v.get("title").and_then(|x| x.as_str()) {
            if !t.is_empty() {
                f.title = t.to_string();
            }
        }
        if let Some(e) = v.get("explanation").and_then(|x| x.as_str()) {
            if !e.is_empty() {
                f.explanation = e.to_string();
            }
        }
        if let Some(p) = v.get("proposed_fix").and_then(|x| x.as_str()) {
            if !p.is_empty() {
                f.proposed_fix = p.to_string();
            }
        }
        if let Some(arr) = v.get("fix_options").and_then(|x| x.as_array()) {
            f.fix_options = arr
                .iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect();
        }
        normalize_fix_options(&mut f.proposed_fix, &mut f.fix_options);
        if let Some(path) = v.get("path").and_then(|x| x.as_str()) {
            if !path.is_empty() {
                f.anchor.path = Some(path.to_string());
                f.paths = vec![path.to_string()];
            }
        }
        if let Some(line) = v.get("line").and_then(|x| x.as_u64()) {
            if line > 0 {
                f.anchor.line = Some(line as u32);
            }
        }

        let changed = before
            != (
                f.title.clone(),
                f.explanation.clone(),
                f.proposed_fix.clone(),
                f.fix_options.clone(),
                f.anchor.path.clone(),
                f.anchor.line,
            );
        return (answer, changed);
    }
    // Plain text (clients without schema support) → keep it on the explanation
    let answer = reply.trim().to_string();
    f.explanation = format!("{}\n\nClarification:\n{answer}", f.explanation);
    (answer, true)
}

fn extract_json_object(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let end = s.rfind('}')?;
    if end > start {
        Some(&s[start..=end])
    } else {
        None
    }
}

fn want_color() -> bool {
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    // stderr isatty — crude check via is_terminal if available; else env
    use std::io::IsTerminal;
    std::io::stderr().is_terminal()
}

fn style_reset() -> &'static str {
    if want_color() {
        "\x1b[0m"
    } else {
        ""
    }
}
fn style_bold() -> &'static str {
    if want_color() {
        "\x1b[1m"
    } else {
        ""
    }
}
fn style_dim(on: bool) -> &'static str {
    if on {
        "\x1b[2m"
    } else {
        ""
    }
}
fn style_sev(sev: &str, on: bool) -> &'static str {
    if !on {
        return "";
    }
    match sev {
        "critical" => "\x1b[1;31m",   // bold red
        "warning" => "\x1b[1;33m",    // bold yellow
        "suggestion" => "\x1b[1;36m", // bold cyan
        _ => "\x1b[1m",
    }
}

fn snippet_for_finding(
    cwd: Option<&Path>,
    head_oid: &str,
    f: &TriageFinding,
    _all: &[TriageFinding],
) -> String {
    let Some(cwd) = cwd else {
        return String::new();
    };
    let path = match f
        .anchor
        .path
        .as_deref()
        .or(f.paths.first().map(|s| s.as_str()))
    {
        Some(p) if !p.is_empty() => p,
        _ => return "(global — no file snippet)".into(),
    };
    let Ok(text) = git_show_file(cwd, head_oid, path) else {
        return format!("(could not read `{path}` at {head_oid})");
    };
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return String::new();
    }

    let line = f.anchor.line.filter(|&l| l > 0);
    let mut note = String::new();
    let (start, end) = if let Some(l) = line {
        let idx = (l as usize).saturating_sub(1);
        if idx >= lines.len() {
            note = format!(
                "\n  (line {l} past end of file at this oid — {n} lines; showing head)",
                n = lines.len()
            );
            (0, 12.min(lines.len()))
        } else {
            let start = idx.saturating_sub(3);
            let end = (idx + 4).min(lines.len());
            (start, end.max(start))
        }
    } else if let Some(s) = f.anchor.start_line.filter(|&l| l > 0) {
        let idx = (s as usize).saturating_sub(1);
        if idx >= lines.len() {
            note = format!(
                "\n  (start_line {s} past end — {n} lines; showing head)",
                n = lines.len()
            );
            (0, 12.min(lines.len()))
        } else {
            let end = (idx + 12).min(lines.len());
            (idx, end.max(idx))
        }
    } else {
        note = "\n  (file-level finding — no single line)".into();
        (0, 12.min(lines.len()))
    };

    let mut out = String::from("```\n");
    for (i, l) in lines[start..end].iter().enumerate() {
        let n = start + i + 1;
        let mark = if line == Some(n as u32) { ">" } else { " " };
        out.push_str(&format!("{mark}{n:>4} | {l}\n"));
    }
    out.push_str("```");
    out.push_str(&note);
    if line.is_none() && note.is_empty() {
        out.push_str("\n  (file-level finding — no single line)");
    }
    out
}

fn severity_rank_triage(s: &str) -> u8 {
    match normalize_severity(s).as_str() {
        "critical" => 0,
        "warning" => 1,
        "suggestion" => 2,
        _ => 3,
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max).collect();
        format!("{t}…")
    }
}

pub fn run_findings_resolve(
    findings_path: &Path,
    cwd: &Path,
    strict: bool,
) -> Result<(FindingsReport, PathBuf)> {
    let mut report: FindingsReport = read_json(findings_path)?;
    let pack: Option<PackReport> = if let Some(p) = &report.pack_path {
        let path = Path::new(p);
        if path.exists() {
            Some(read_json(path)?)
        } else {
            None
        }
    } else {
        None
    };

    // Prefer PR head oid when posting against a PR
    if let Some(pr) = report.pr_number {
        if let Ok((owner, name)) = split_repo(&report.repo) {
            if let Ok(Some(head)) = fetch_pr_head_oid(cwd, &owner, &name, pr) {
                report.head_oid = head;
            }
        }
    }
    report.head_oid = resolve_oid(cwd, &report.head_oid)?;

    let pr_patches: Option<std::collections::HashMap<String, String>> =
        if let Some(pr) = report.pr_number {
            if let Ok((owner, name)) = split_repo(&report.repo) {
                match fetch_pr_file_patches(cwd, &owner, &name, pr) {
                    Ok(m) => Some(m),
                    Err(e) => {
                        eprintln!("scrutiny findings-resolve: warn: PR files fetch failed: {e:#}");
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

    let base_ref = report.base_ref.clone();
    let mut critical_fail = false;
    let mut diff_cache: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    for f in &mut report.findings {
        if f.include == Some(false) {
            f.status = "skipped".into();
            continue;
        }
        // Resolve candidates: include true, or undecided (still try anchors for later)
        let Some(path) = f.anchor.path.clone().or_else(|| f.paths.first().cloned()) else {
            if f.include == Some(true) && f.severity == "critical" {
                critical_fail = true;
            }
            f.anchor.line_resolved = false;
            f.fail_reason = Some("no path for anchor".into());
            continue;
        };
        f.anchor.path = Some(path.clone());

        // Branch diff (triple-dot) is the authority. GitHub's patch is often missing
        // on large files; without a diff, a line comment can land on unchanged code
        // in a file the PR merely touches.
        let file_diff = diff_cache
            .entry(path.clone())
            .or_insert_with(|| {
                branch_file_diff(
                    cwd,
                    &base_ref,
                    &report.head_oid,
                    &path,
                    pr_patches.as_ref(),
                    pack.as_ref(),
                )
            })
            .clone();

        let resolved_line = f.anchor.line.filter(|&l| l > 0);
        let file_text = git_show_file(cwd, &report.head_oid, &path);
        // A fully deleted file has no head blob. Keep going only when the branch
        // diff itself proves this anchor is a deleted line.
        let lines: Vec<String> = match &file_text {
            Ok(text) => text.lines().map(|l| l.to_string()).collect(),
            Err(_) => {
                let deleted = resolved_line
                    .and_then(|line| {
                        file_diff
                            .as_deref()
                            .and_then(|diff| locate_changed_line(diff, line, f.needle.as_deref()))
                    })
                    .filter(|hit| hit.side == "LEFT");
                if deleted.is_none() {
                    f.anchor.line_resolved = false;
                    f.fail_reason = Some(format!("git show {}:{} failed", report.head_oid, path));
                    if f.include == Some(true) && f.severity == "critical" {
                        critical_fail = true;
                    }
                    continue;
                }
                Vec::new()
            }
        };

        if let Some(line) = resolved_line {
            let hit = file_diff
                .as_deref()
                .and_then(|diff| locate_changed_line(diff, line, f.needle.as_deref()));
            if let Some(hit) = hit {
                if hit.side == "RIGHT" {
                    if hit.line as usize > lines.len() {
                        f.anchor.line_resolved = false;
                        f.anchor.in_diff = Some(false);
                        f.fail_reason = Some(format!(
                            "line {} out of range (file has {} lines)",
                            hit.line,
                            lines.len()
                        ));
                        if f.include == Some(true) && f.severity == "critical" {
                            critical_fail = true;
                        }
                        continue;
                    }
                    let text = lines[(hit.line as usize) - 1].clone();
                    if let Some(expected) = &f.anchor.line_text {
                        if expected.trim() != text.trim() {
                            f.fail_reason = Some("line_text mismatch; updated to actual".into());
                        } else {
                            f.fail_reason = None;
                        }
                    } else {
                        f.fail_reason = None;
                    }
                    f.anchor.line_text = Some(text);
                } else if let Ok(base_text) = git_show_file(cwd, &base_ref, &path) {
                    let blines: Vec<&str> = base_text.lines().collect();
                    if hit.line > 0 && (hit.line as usize) <= blines.len() {
                        f.anchor.line_text = Some(blines[(hit.line as usize) - 1].to_string());
                    }
                    f.fail_reason = None;
                } else {
                    f.fail_reason = None;
                }
                f.anchor.line = Some(hit.line);
                f.anchor.side = hit.side.to_string();
                f.anchor.line_resolved = true;
                f.anchor.in_diff = Some(true);
                // A range that includes unchanged lines highlights code the branch did not touch.
                f.anchor.start_line = file_diff.as_deref().and_then(|diff| {
                    narrow_start_line(diff, hit.side, f.anchor.start_line, hit.line)
                });
            } else {
                f.anchor.in_diff = Some(false);
                f.anchor.line_resolved = false;
                f.anchor.start_line = None;
                f.fail_reason = Some(format!(
                    "line {line} is not an added or deleted line in the branch diff for `{path}` — comment not posted"
                ));
            }
        } else {
            let changed = file_diff.as_deref().map(diff_has_change).unwrap_or(false);
            f.anchor.line = None;
            f.anchor.line_resolved = false;
            f.anchor.in_diff = Some(changed);
            if changed || f.anchor.path.is_none() {
                f.fail_reason = None;
            } else {
                f.fail_reason = Some(format!(
                    "`{path}` has no added or deleted lines in the branch diff — comment not posted"
                ));
            }
        }

        if let (Some(start), Some(end)) = (f.anchor.start_line, f.anchor.line) {
            if start > end {
                f.anchor.line_resolved = false;
                f.fail_reason = Some("start_line > line".into());
            }
        }
    }

    write_json_pretty(findings_path, &report)?;
    if strict && critical_fail {
        bail!("findings-resolve: included critical finding(s) could not resolve line anchors");
    }
    Ok((report, findings_path.to_path_buf()))
}

pub fn run_findings_validate(findings_path: &Path) -> Result<(FindingsReport, PathBuf)> {
    let report: FindingsReport = read_json(findings_path)?;
    let mut errs = Vec::new();

    // review.event is prompted by post-comments — not required here

    for f in &report.findings {
        if f.include.is_none() {
            errs.push(format!("{}: include not decided", f.id));
            continue;
        }
        if f.include != Some(true) {
            continue;
        }
        if f.comment_body
            .as_ref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
        {
            errs.push(format!("{}: comment_body required when include=true", f.id));
        }
        if !f.fix_options.is_empty() && f.chosen_option.is_none() {
            errs.push(format!(
                "{}: chosen_option required when fix_options non-empty",
                f.id
            ));
        }
        // Out-of-diff lines are dropped at post (not retargeted). Path optional for global notes.
        let has_path = f
            .anchor
            .path
            .as_ref()
            .or(f.paths.first())
            .map(|p| !p.is_empty())
            .unwrap_or(false);
        if !has_path {
            // global body OK
        }
    }

    // pr_number optional here — post-comments / review orchestrator gate on it

    if !errs.is_empty() {
        bail!("findings-validate failed:\n  - {}", errs.join("\n  - "));
    }
    Ok((report, findings_path.to_path_buf()))
}

#[derive(Debug, Clone)]
pub struct PostCommentsInput {
    pub findings_path: PathBuf,
    pub cwd: PathBuf,
    pub strict: bool,
    /// If set, skip interactive prompt. Else prompt on stderr/stdin when review.event missing.
    pub event: Option<String>,
    /// When true (`-y` / `--yes`), take suggested defaults for pending-review + event menus.
    pub accept_suggested: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostResult {
    pub version: u32,
    pub findings_path: String,
    pub review_id: Option<u64>,
    pub html_url: Option<String>,
    pub event: String,
    pub posted_comments: u32,
    pub body_fallback_comments: u32,
    pub failed: Vec<String>,
}

pub fn run_post_comments(input: PostCommentsInput) -> Result<(PostResult, PathBuf)> {
    // Re-resolve then validate (findings triage completeness — not review.event)
    run_findings_resolve(&input.findings_path, &input.cwd, input.strict)?;
    let (mut report, _) = run_findings_validate(&input.findings_path)?;

    let pr = report.pr_number.context("pr_number required to post")?;
    let (owner, name) = split_repo(&report.repo)?;

    ensure_gh()?;

    let CommentPayloads {
        api_comments,
        comment_ids,
        body_fallbacks,
        failed,
    } = build_comment_payloads(&mut report, input.strict)?;

    let resume_cmd = format!(
        "scrutiny post-comments --findings {} --cwd {}",
        input.findings_path.display(),
        input.cwd.display()
    );
    let append_ctx = AppendCtx {
        api_comments: &api_comments,
        comment_ids: &comment_ids,
        resume_cmd: &resume_cmd,
    };

    let mut review_body = report
        .review
        .body
        .clone()
        .unwrap_or_else(|| default_review_body(&report));
    review_body = ensure_ai_tag(&review_body);
    if !body_fallbacks.is_empty() {
        review_body.push_str("\n\n### Global notes\n");
        for b in &body_fallbacks {
            review_body.push_str(b);
            review_body.push('\n');
        }
    }

    // Pending review owned by current user?
    let pending = find_pending_review(&input.cwd, &owner, &name, pr)?;

    let event;
    let resp;
    let posted;

    if let Some(ref pending) = pending {
        let pending_drafts =
            list_pending_review_comments(&input.cwd, &owner, &name, pr, pending.id)?;
        eprintln!(
            "scrutiny post-comments: pending review #{} — {} draft comment(s):",
            pending.id,
            pending_drafts.len()
        );
        for c in &pending_drafts {
            let path = c.get("path").and_then(|p| p.as_str()).unwrap_or("?");
            if let Some(line) = c.get("line").and_then(|l| l.as_u64()) {
                eprintln!("  - {path}:{line}");
            } else {
                eprintln!("  - {path} (file)");
            }
        }
        let choice = {
            use std::io::{self, IsTerminal, Write};
            if input.accept_suggested {
                eprintln!(
                    "scrutiny post-comments: auto-accept — add findings to pending review, then submit"
                );
                "1".to_string()
            } else if io::stdin().is_terminal() && io::stderr().is_terminal() {
                use dialoguer::{theme::ColorfulTheme, Select};
                let items = [
                    "Add findings to pending review, then submit (drafts kept)",
                    "Submit pending as-is, then post findings as a separate review",
                ];
                let sel = Select::with_theme(&ColorfulTheme::default())
                    .with_prompt("Pending review")
                    .items(&items)
                    .default(0)
                    .interact()
                    .context("pending review menu")?;
                if sel == 0 {
                    "1".to_string()
                } else {
                    "2".to_string()
                }
            } else {
                eprintln!("  1) Add findings to pending review, then submit (drafts kept)");
                eprintln!("  2) Submit pending as-is, then post findings as a separate review");
                eprint!("Enter 1 or 2: ");
                let _ = io::stderr().flush();
                read_stdin_line()?
            }
        };
        match choice.trim() {
            "1" => {
                event = resolve_review_event(&mut report, &input)?;
                report.review.event = Some(event.clone());
                write_json_pretty(&input.findings_path, &report)?;
                let (r, p) = finish_pending_with_comments(
                    &input.cwd,
                    &owner,
                    &name,
                    pr,
                    pending,
                    &event,
                    &review_body,
                    &append_ctx,
                )?;
                resp = r;
                posted = p;
            }
            "2" => {
                eprintln!("Close pending review as:");
                let close_event = prompt_event_choice(
                    "  (closing does not attach new findings to the old review)",
                )?;
                let _ = submit_review_event(
                    &input.cwd,
                    &owner,
                    &name,
                    pr,
                    pending.id,
                    &close_event,
                    None,
                )?;
                eprintln!("Pending review closed as {close_event}.");
                event = resolve_review_event(&mut report, &input)?;
                report.review.event = Some(event.clone());
                if report.review.body.is_none() {
                    report.review.body = Some(default_review_body(&report));
                }
                write_json_pretty(&input.findings_path, &report)?;
                let (r, p) = create_new_review(
                    &input.cwd,
                    &owner,
                    &name,
                    pr,
                    &report,
                    &event,
                    &review_body,
                    &append_ctx,
                )?;
                resp = r;
                posted = p;
            }
            other => bail!("expected 1 or 2, got {other}"),
        }
    } else {
        event = resolve_review_event(&mut report, &input)?;
        report.review.event = Some(event.clone());
        if report.review.body.is_none() {
            report.review.body = Some(default_review_body(&report));
        }
        write_json_pretty(&input.findings_path, &report)?;
        let (r, p) = create_new_review(
            &input.cwd,
            &owner,
            &name,
            pr,
            &report,
            &event,
            &review_body,
            &append_ctx,
        )?;
        resp = r;
        posted = p;
    }

    for f in report.findings.iter_mut() {
        // build_comment_payloads already moved these off "pending".
        if f.include == Some(true)
            && matches!(f.status.as_str(), "pending" | "ready" | "ready_file")
        {
            f.status = "posted".into();
        }
    }
    finalize_post(
        &mut report,
        &input.findings_path,
        resp,
        &event,
        posted,
        body_fallbacks.len() as u32,
        failed,
    )
}

/// Payloads to post, plus the finding id behind each one (same order as
/// `api_comments`) so a partial failure can name what did not land.
struct CommentPayloads {
    api_comments: Vec<Value>,
    comment_ids: Vec<String>,
    body_fallbacks: Vec<String>,
    failed: Vec<String>,
}

fn build_comment_payloads(report: &mut FindingsReport, strict: bool) -> Result<CommentPayloads> {
    let mut api_comments: Vec<Value> = Vec::new();
    let mut comment_ids: Vec<String> = Vec::new();
    let body_fallbacks: Vec<String> = Vec::new();
    let failed: Vec<String> = Vec::new();

    for f in report.findings.iter_mut() {
        if f.include != Some(true) {
            continue;
        }
        let body = ensure_ai_tag(f.comment_body.as_deref().unwrap_or(""));
        f.comment_body = Some(body.clone());

        let path = f
            .anchor
            .path
            .clone()
            .or_else(|| f.paths.first().cloned())
            .filter(|p| !p.is_empty());
        let line = f.anchor.line.filter(|&l| l > 0);
        // Fail closed: a line comment only when resolve proved the line was added or deleted.
        let line_usable = f.anchor.line_resolved
            && line.is_some()
            && path.is_some()
            && f.anchor.in_diff == Some(true);

        if line.is_some() && !line_usable {
            eprintln!(
                "scrutiny post-comments: {} line is not an added or deleted line in the branch diff — skipped",
                f.id
            );
            f.status = "skipped".into();
            if f.fail_reason.is_none() {
                f.fail_reason = Some(
                    "line is not a changed line in the branch diff — comment not posted".into(),
                );
            }
            if strict && f.severity == "critical" {
                bail!(
                    "strict: critical {} is not on a changed line in the branch diff",
                    f.id
                );
            }
            continue;
        }

        if line_usable {
            let mut c = json!({
                "path": path,
                "side": f.anchor.side,
                "line": line,
                "body": body,
            });
            if let Some(start) = f.anchor.start_line {
                if let Some(end) = line {
                    if start > 0 && start < end {
                        c["start_line"] = json!(start);
                        c["start_side"] = json!(f.anchor.side);
                    }
                }
            }
            api_comments.push(c);
            comment_ids.push(f.id.clone());
            f.status = "ready".into();
            f.fail_reason = None;
            continue;
        }

        // No proven changed line: do not post a file comment or a review-body note.
        // Those attach the finding to code the branch did not change.
        let _ = (path, body);
        eprintln!(
            "scrutiny post-comments: {} has no added or deleted line — skipped",
            f.id
        );
        f.status = "skipped".into();
        if f.fail_reason.is_none() {
            f.fail_reason =
                Some("not a changed line in the branch diff — comment not posted".into());
        }
        if strict && f.severity == "critical" {
            bail!(
                "strict: critical {} is not on a changed line in the branch diff",
                f.id
            );
        }
    }
    Ok(CommentPayloads {
        api_comments,
        comment_ids,
        body_fallbacks,
        failed,
    })
}

fn create_new_review(
    cwd: &Path,
    owner: &str,
    name: &str,
    pr: u64,
    report: &FindingsReport,
    event: &str,
    review_body: &str,
    ctx: &AppendCtx<'_>,
) -> Result<(Value, u32)> {
    // Create a PENDING review with only the summary body and no inline comments.
    // All findings are added as independent threads via GraphQL so each appears
    // as its own comment (not bundled into the review body text).
    let (pending_resp, _) = post_pull_request_review(
        cwd,
        owner,
        name,
        pr,
        &report.head_oid,
        review_body,
        None,
        &[],
    )?;
    let review_id = pending_resp
        .get("id")
        .and_then(|i| i.as_u64())
        .context("new pending review missing id")?;
    let node_id = pending_resp
        .get("node_id")
        .and_then(|n| n.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .context("new pending review missing node_id")?;
    let pending = PendingReview {
        id: review_id,
        node_id,
    };
    finish_pending_with_comments(cwd, owner, name, pr, &pending, event, review_body, ctx)
}

/// POST create-review. `event = None` leaves the review PENDING.
fn post_pull_request_review(
    cwd: &Path,
    owner: &str,
    name: &str,
    pr: u64,
    commit_id: &str,
    body: &str,
    event: Option<&str>,
    line_comments: &[Value],
) -> Result<(Value, u32)> {
    let endpoint = format!("repos/{owner}/{name}/pulls/{pr}/reviews");
    let payload_path = temp_artifact_path("scrutiny", "review", "payload");

    let try_post = |comments: &[Value]| -> Result<(Value, bool)> {
        let mut payload = json!({
            "commit_id": commit_id,
            "body": body,
            "comments": comments,
        });
        if let Some(ev) = event {
            payload["event"] = json!(ev);
        }
        write_json_pretty(&payload_path, &payload)?;
        let output = gh_output_retry(
            cwd,
            &["api", "--method", "POST", &endpoint],
            Some(&payload_path),
        )
        .context("run gh api POST review")?;
        if output.status.success() {
            let resp: Value =
                serde_json::from_slice(&output.stdout).context("parse review resp")?;
            return Ok((resp, true));
        }
        let err = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        if err.contains("pending review") || stdout.contains("pending review") {
            bail!(
                "gh api failed due to a pending review. Re-run post-comments — it will ask how to handle it.\n{err} {stdout}"
            );
        }
        Ok((
            json!({
                "stderr": err.to_string(),
                "stdout": stdout.to_string(),
            }),
            false,
        ))
    };

    let (resp, ok) = try_post(line_comments)?;
    if ok {
        return Ok((resp, line_comments.len() as u32));
    }

    let stripped: Vec<Value> = line_comments
        .iter()
        .map(|c| {
            let mut c = c.clone();
            if let Some(obj) = c.as_object_mut() {
                obj.remove("start_line");
                obj.remove("start_side");
            }
            c
        })
        .collect();
    let had_multiline = line_comments.iter().any(|c| c.get("start_line").is_some());
    if had_multiline {
        eprintln!("scrutiny post-comments: retry without start_line/start_side…");
        let (resp2, ok2) = try_post(&stripped)?;
        if ok2 {
            return Ok((resp2, stripped.len() as u32));
        }
        let err = resp2.get("stderr").and_then(|v| v.as_str()).unwrap_or("");
        let stdout = resp2.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
        bail!(
            "gh api review failed (after stripping multilines). No body dump — fix anchors / PR head and re-run.\n{err}\n{stdout}\npayload: {}",
            payload_path.display()
        );
    }

    let err = resp.get("stderr").and_then(|v| v.as_str()).unwrap_or("");
    let stdout = resp.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
    bail!(
        "gh api review failed. No body dump — line comments must attach on the PR diff.\n{err}\n{stdout}\npayload: {}",
        payload_path.display()
    );
}

struct PendingReview {
    id: u64,
    node_id: String,
}

fn find_pending_review(
    cwd: &Path,
    owner: &str,
    name: &str,
    pr: u64,
) -> Result<Option<PendingReview>> {
    let login = gh_json(cwd, &["api", "user", "-q", ".login"])?
        .as_str()
        .unwrap_or("")
        .to_string();
    if login.is_empty() {
        return Ok(None);
    }
    let endpoint = format!("repos/{owner}/{name}/pulls/{pr}/reviews");
    let reviews = gh_json(cwd, &["api", &endpoint])?;
    let Some(arr) = reviews.as_array() else {
        return Ok(None);
    };
    for r in arr {
        let state = r.get("state").and_then(|s| s.as_str()).unwrap_or("");
        let user = r
            .pointer("/user/login")
            .and_then(|s| s.as_str())
            .unwrap_or("");
        if state.eq_ignore_ascii_case("PENDING") && user == login {
            let id = r
                .get("id")
                .and_then(|i| i.as_u64())
                .context("pending review missing id")?;
            let node_id = r
                .get("node_id")
                .and_then(|n| n.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .with_context(|| {
                    format!("pending review #{id} missing node_id (needed for GraphQL append)")
                })?;
            return Ok(Some(PendingReview { id, node_id }));
        }
    }
    Ok(None)
}

/// Everything the append step needs beyond the GitHub coordinates: which
/// finding each payload came from, and the command that resumes a partial run.
struct AppendCtx<'a> {
    api_comments: &'a [Value],
    comment_ids: &'a [String],
    resume_cmd: &'a str,
}

/// Identity of an already-appended draft thread: skip re-posting these so a
/// re-run after a partial failure never duplicates.
fn draft_key(c: &Value) -> (String, u64, String) {
    (
        c.get("path")
            .and_then(|p| p.as_str())
            .unwrap_or("")
            .to_string(),
        c.get("line").and_then(|l| l.as_u64()).unwrap_or(0),
        c.get("body")
            .and_then(|b| b.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
    )
}

/// Append findings onto an existing PENDING review via GraphQL, then submit it.
/// Existing draft comments stay on GitHub (no delete/recreate) and are skipped
/// rather than duplicated. On a partial failure the review is left PENDING so
/// re-running posts only what is missing.
fn finish_pending_with_comments(
    cwd: &Path,
    owner: &str,
    name: &str,
    pr: u64,
    pending: &PendingReview,
    event: &str,
    review_body: &str,
    ctx: &AppendCtx<'_>,
) -> Result<(Value, u32)> {
    let existing: std::collections::HashSet<(String, u64, String)> =
        list_pending_review_comments(cwd, owner, name, pr, pending.id)
            .unwrap_or_default()
            .iter()
            .map(draft_key)
            .collect();

    let total = ctx.api_comments.len();
    let mut skipped = 0u32;
    let mut appended = 0u32;
    let mut failures: Vec<(String, String)> = Vec::new();

    eprintln!(
        "scrutiny post-comments: appending {total} comment(s) to pending #{} via GraphQL…",
        pending.id
    );

    for (i, c) in ctx.api_comments.iter().enumerate() {
        let fid = ctx
            .comment_ids
            .get(i)
            .cloned()
            .unwrap_or_else(|| format!("#{}", i + 1));
        if existing.contains(&draft_key(c)) {
            skipped += 1;
            continue;
        }
        match add_pending_review_thread(cwd, &pending.node_id, c) {
            Ok(()) => appended += 1,
            Err(e) => {
                eprintln!(
                    "scrutiny post-comments: {fid} ({}/{total}) failed: {e:#}",
                    i + 1
                );
                failures.push((fid, format!("{e:#}")));
            }
        }
    }

    if skipped > 0 {
        eprintln!(
            "scrutiny post-comments: {skipped} comment(s) already on pending #{} — skipped",
            pending.id
        );
    }

    if !failures.is_empty() {
        let ids: Vec<&str> = failures.iter().map(|(id, _)| id.as_str()).collect();
        bail!(
            "{}/{total} comment(s) did not post ({}).\n\
             Pending review #{} kept — the {} already on it are safe.\n\
             Resume (posts only the missing ones):\n  {}",
            failures.len(),
            ids.join(", "),
            pending.id,
            appended + skipped,
            ctx.resume_cmd
        );
    }

    eprintln!(
        "scrutiny post-comments: submitting pending #{} as {event}…",
        pending.id
    );
    let resp = submit_review_event(cwd, owner, name, pr, pending.id, event, Some(review_body))?;
    let posted = appended + skipped;
    eprintln!("scrutiny post-comments: append ok — {posted} comment(s) submitted as {event}");
    Ok((resp, posted))
}

const ADD_THREAD_MUTATION: &str = r#"
mutation($input: AddPullRequestReviewThreadInput!) {
  addPullRequestReviewThread(input: $input) {
    thread { id }
  }
}
"#;

fn add_pending_review_thread(cwd: &Path, review_node_id: &str, comment: &Value) -> Result<()> {
    let body = comment
        .get("body")
        .and_then(|b| b.as_str())
        .filter(|s| !s.is_empty())
        .context("comment body required")?;
    let path = comment
        .get("path")
        .and_then(|p| p.as_str())
        .filter(|s| !s.is_empty())
        .context("comment path required")?;

    let is_file = comment.get("subject_type").and_then(|s| s.as_str()) == Some("file")
        || comment.get("line").and_then(|l| l.as_u64()).unwrap_or(0) == 0;

    let mut input = json!({
        "pullRequestReviewId": review_node_id,
        "body": body,
        "path": path,
    });

    if is_file {
        input["subjectType"] = json!("FILE");
    } else {
        let line = comment
            .get("line")
            .and_then(|l| l.as_u64())
            .context("line comment missing line")?;
        input["subjectType"] = json!("LINE");
        input["line"] = json!(line);
        input["side"] = json!(comment
            .get("side")
            .and_then(|s| s.as_str())
            .unwrap_or("RIGHT"));
        if let Some(start) = comment.get("start_line").and_then(|l| l.as_u64()) {
            if start > 0 && start < line {
                input["startLine"] = json!(start);
                if let Some(ss) = comment.get("start_side").and_then(|s| s.as_str()) {
                    input["startSide"] = json!(ss);
                }
            }
        }
    }

    let try_add = |input: &Value| -> Result<()> {
        let data = gh_graphql(cwd, ADD_THREAD_MUTATION, &json!({ "input": input }))?;
        if data
            .pointer("/addPullRequestReviewThread/thread/id")
            .and_then(|v| v.as_str())
            .is_none()
        {
            bail!("addPullRequestReviewThread returned no thread id: {data}");
        }
        Ok(())
    };

    match try_add(&input) {
        Ok(()) => Ok(()),
        // Only a rejected anchor is worth re-shaping. A transient failure has
        // already exhausted its own backoff — stripping the range here would
        // just mask the real cause.
        Err(first_err)
            if input.get("startLine").is_some() && !is_transient(&format!("{first_err:#}")) =>
        {
            eprintln!("scrutiny post-comments: GraphQL retry without startLine/startSide…");
            let mut stripped = input.clone();
            if let Some(obj) = stripped.as_object_mut() {
                obj.remove("startLine");
                obj.remove("startSide");
            }
            try_add(&stripped).with_context(|| format!("after multiline strip: {first_err:#}"))
        }
        Err(e) => Err(e),
    }
}

fn list_pending_review_comments(
    cwd: &Path,
    owner: &str,
    name: &str,
    pr: u64,
    review_id: u64,
) -> Result<Vec<Value>> {
    let endpoint = format!("repos/{owner}/{name}/pulls/{pr}/reviews/{review_id}/comments");
    let v = gh_json(cwd, &["api", &endpoint, "--paginate"])?;
    let Some(arr) = v.as_array() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for c in arr {
        let body = c.get("body").and_then(|b| b.as_str()).unwrap_or("");
        let path = c.get("path").and_then(|p| p.as_str()).unwrap_or("");
        if path.is_empty() || body.is_empty() {
            continue;
        }
        let mut draft = json!({
            "path": path,
            "body": body,
        });
        if let Some(line) = c.get("line").and_then(|l| l.as_u64()) {
            draft["line"] = json!(line);
            if let Some(side) = c.get("side").and_then(|s| s.as_str()) {
                draft["side"] = json!(side);
            } else {
                draft["side"] = json!("RIGHT");
            }
            if let Some(start) = c.get("start_line").and_then(|l| l.as_u64()) {
                if start > 0 && start < line {
                    draft["start_line"] = json!(start);
                    if let Some(ss) = c.get("start_side").and_then(|s| s.as_str()) {
                        draft["start_side"] = json!(ss);
                    }
                }
            }
        } else if c.get("subject_type").and_then(|s| s.as_str()) == Some("file")
            || c.get("line").is_none()
        {
            draft["subject_type"] = json!("file");
        } else {
            continue;
        }
        out.push(draft);
    }
    Ok(out)
}

fn submit_review_event(
    cwd: &Path,
    owner: &str,
    name: &str,
    pr: u64,
    review_id: u64,
    event: &str,
    body: Option<&str>,
) -> Result<Value> {
    let endpoint = format!("repos/{owner}/{name}/pulls/{pr}/reviews/{review_id}/events");
    let mut payload = json!({ "event": event });
    if let Some(b) = body.filter(|s| !s.is_empty()) {
        payload["body"] = json!(b);
    }
    let payload_path = temp_artifact_path("scrutiny", "pending", "event");
    write_json_pretty(&payload_path, &payload)?;
    let output = gh_output_retry(
        cwd,
        &["api", "--method", "POST", &endpoint],
        Some(&payload_path),
    )
    .context("submit review event")?;
    if !output.status.success() {
        bail!(
            "failed to submit review event: {} {}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
    }
    serde_json::from_slice(&output.stdout).context("parse submit event resp")
}

fn gh_graphql(cwd: &Path, query: &str, variables: &Value) -> Result<Value> {
    let payload = json!({
        "query": query,
        "variables": variables,
    });
    let payload_path = temp_artifact_path("scrutiny", "graphql", "payload");
    write_json_pretty(&payload_path, &payload)?;
    let output = gh_output_retry(cwd, &["api", "graphql"], Some(&payload_path))
        .context("run gh api graphql")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        bail!("gh api graphql failed: {stderr} {stdout}");
    }
    let resp: Value = serde_json::from_str(stdout.trim()).context("parse graphql resp")?;
    if let Some(errors) = resp.get("errors").and_then(|e| e.as_array()) {
        if !errors.is_empty() {
            let msgs: Vec<String> = errors
                .iter()
                .map(|e| {
                    e.get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("unknown")
                        .to_string()
                })
                .collect();
            bail!("graphql errors: {}", msgs.join("; "));
        }
    }
    Ok(resp.get("data").cloned().unwrap_or(Value::Null))
}

fn gh_json(cwd: &Path, args: &[&str]) -> Result<Value> {
    let output = gh_output_retry(cwd, args, None)?;
    if !output.status.success() {
        bail!(
            "gh {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // -q may print raw string without quotes
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        return Ok(Value::Null);
    }
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        return Ok(v);
    }
    Ok(Value::String(text))
}

fn read_stdin_line() -> Result<String> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .context("read stdin")?;
    Ok(line.trim().to_string())
}

fn prompt_event_choice(extra: &str) -> Result<String> {
    use std::io::{self, IsTerminal};

    eprintln!("scrutiny post-comments: review action?");
    if !extra.is_empty() {
        eprintln!("{extra}");
    }

    let event = if io::stdin().is_terminal() && io::stderr().is_terminal() {
        use dialoguer::{theme::ColorfulTheme, Select};
        let items = [
            "COMMENT — comments only",
            "REQUEST_CHANGES — block the PR",
            "APPROVE — approve",
        ];
        let sel = Select::with_theme(&ColorfulTheme::default())
            .with_prompt("Review event")
            .items(&items)
            .default(0)
            .interact()
            .context("review event menu")?;
        match sel {
            0 => "COMMENT",
            1 => "REQUEST_CHANGES",
            _ => "APPROVE",
        }
        .to_string()
    } else {
        eprintln!("  1) COMMENT       — comments only");
        eprintln!("  2) REQUEST_CHANGES — block the PR");
        eprintln!("  3) APPROVE       — approve");
        eprint!("Enter 1, 2, 3 (or COMMENT / REQUEST_CHANGES / APPROVE): ");
        use std::io::Write;
        let _ = std::io::stderr().flush();
        let choice = read_stdin_line()?;
        match choice.as_str() {
            "1" | "c" | "C" => "COMMENT".into(),
            "2" | "r" | "R" => "REQUEST_CHANGES".into(),
            "3" | "a" | "A" => "APPROVE".into(),
            other => other.to_string(),
        }
    };
    normalize_event(&event)
}

fn finalize_post(
    report: &mut FindingsReport,
    findings_path: &Path,
    resp: Value,
    event: &str,
    posted_comments: u32,
    body_fallback_comments: u32,
    failed: Vec<String>,
) -> Result<(PostResult, PathBuf)> {
    let review_id = resp.get("id").and_then(|v| v.as_u64());
    let html_url = resp
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    report.review.posted = true;
    report.review.review_id = review_id;
    report.review.html_url = html_url.clone();
    report.review.body = Some(ensure_ai_tag(report.review.body.as_deref().unwrap_or("")));
    write_json_pretty(findings_path, report)?;

    let result = PostResult {
        version: 1,
        findings_path: findings_path.display().to_string(),
        review_id,
        html_url,
        event: event.into(),
        posted_comments,
        body_fallback_comments,
        failed,
    };
    let out = temp_artifact_path(&report.repo, "post", "result");
    write_json_pretty(&out, &result)?;
    Ok((result, out))
}

fn resolve_review_event(report: &mut FindingsReport, input: &PostCommentsInput) -> Result<String> {
    if let Some(ev) = &input.event {
        return normalize_event(ev);
    }
    if let Some(ev) = &report.review.event {
        return normalize_event(ev);
    }
    if input.accept_suggested {
        eprintln!("scrutiny post-comments: --yes — review event COMMENT");
        return Ok("COMMENT".into());
    }
    let (crit, warn, sug) = included_counts(report);
    prompt_event_choice(&format!(
        "  Included to post: {crit} critical, {warn} warning, {sug} suggestion"
    ))
}

fn normalize_event(raw: &str) -> Result<String> {
    match raw.trim().to_ascii_uppercase().replace('-', "_").as_str() {
        "COMMENT" | "COMMENTS" => Ok("COMMENT".into()),
        "REQUEST_CHANGES" | "REQUESTCHANGES" | "CHANGES" => Ok("REQUEST_CHANGES".into()),
        "APPROVE" | "APPROVED" => Ok("APPROVE".into()),
        other => bail!("invalid review event {other} (COMMENT|REQUEST_CHANGES|APPROVE)"),
    }
}

fn included_counts(report: &FindingsReport) -> (u32, u32, u32) {
    let mut crit = 0u32;
    let mut warn = 0u32;
    let mut sug = 0u32;
    for f in &report.findings {
        if f.include != Some(true) || f.status == "skipped" {
            continue;
        }
        match normalize_severity(&f.severity).as_str() {
            "critical" => crit += 1,
            "warning" => warn += 1,
            _ => sug += 1,
        }
    }
    (crit, warn, sug)
}

fn default_review_body(report: &FindingsReport) -> String {
    let mut crit = 0u32;
    let mut warn = 0u32;
    let mut sug = 0u32;
    for f in &report.findings {
        if f.include != Some(true) || f.status == "skipped" {
            continue;
        }
        match normalize_severity(&f.severity).as_str() {
            "critical" => crit += 1,
            "warning" => warn += 1,
            _ => sug += 1,
        }
    }
    format!("Scrutiny review: {crit} critical, {warn} warning, {sug} suggestion.")
}

fn ensure_ai_tag(body: &str) -> String {
    let trimmed = body.trim_end();
    if trimmed.ends_with(AI_AGENT_TAG) {
        trimmed.to_string()
    } else if trimmed.is_empty() {
        AI_AGENT_TAG.to_string()
    } else {
        format!("{trimmed}\n\n{AI_AGENT_TAG}")
    }
}

/// Triple-dot branch diff for `path`. Empty string means git succeeded and the
/// path is not part of the branch change — do not fall through to a patch that
/// could bless an unrelated line. GitHub's `patch` is fallback only when git fails.
fn branch_file_diff(
    cwd: &Path,
    base_ref: &str,
    head_oid: &str,
    path: &str,
    pr_patches: Option<&std::collections::HashMap<String, String>>,
    pack: Option<&crate::pack::PackReport>,
) -> Option<String> {
    if !base_ref.is_empty() && !head_oid.is_empty() {
        match crate::git::diff_unified_paths(cwd, base_ref, head_oid, &[path.to_string()]) {
            Ok(diff) => return Some(diff),
            Err(e) => {
                eprintln!("scrutiny findings-resolve: warn: git diff `{path}`: {e:#}");
            }
        }
    }
    if let Some(p) = pr_patches
        .and_then(|m| m.get(path))
        .filter(|s| !s.trim().is_empty())
    {
        return Some(p.clone());
    }
    pack.and_then(|p| p.slices.iter().find(|s| s.path == path))
        .map(|s| s.unified_diff.clone())
        .filter(|s| !s.trim().is_empty())
}

#[derive(Clone, Copy)]
struct ChangedAnchor {
    line: u32,
    side: &'static str,
}

enum DiffChange<'a> {
    Added { line: u32, text: &'a str },
    Deleted { line: u32, text: &'a str },
}

fn is_diff_noise(line: &str) -> bool {
    line.is_empty()
        || line.starts_with('\\')
        || line.starts_with("diff ")
        || line.starts_with("index ")
        || line.starts_with("new file")
        || line.starts_with("deleted file")
        || line.starts_with("similarity ")
        || line.starts_with("dissimilarity ")
        || line.starts_with("rename ")
        || line.starts_with("old mode")
        || line.starts_with("new mode")
        || line.starts_with("Binary ")
}

fn hunk_side_cursors(header_rest: &str) -> (u32, u32) {
    let old_line = header_rest
        .split('-')
        .nth(1)
        .and_then(|minus| {
            minus
                .split(|c: char| c == ',' || c == ' ')
                .next()
                .and_then(|s| s.parse::<u32>().ok())
        })
        .unwrap_or(0)
        .saturating_sub(1);
    let new_line = header_rest
        .split('+')
        .nth(1)
        .and_then(|plus| {
            plus.split(|c: char| c == ',' || c == ' ')
                .next()
                .and_then(|s| s.parse::<u32>().ok())
        })
        .unwrap_or(0)
        .saturating_sub(1);
    (old_line, new_line)
}

fn each_diff_change<'a>(diff: &'a str, mut f: impl FnMut(DiffChange<'a>)) {
    let mut old_line: u32 = 0;
    let mut new_line: u32 = 0;
    for diff_line in diff.lines() {
        if let Some(rest) = diff_line.strip_prefix("@@") {
            let (old_start, new_start) = hunk_side_cursors(rest);
            old_line = old_start;
            new_line = new_start;
            continue;
        }
        if diff_line.starts_with("+++") || diff_line.starts_with("---") || is_diff_noise(diff_line)
        {
            continue;
        }
        if let Some(text) = diff_line.strip_prefix('+') {
            new_line += 1;
            f(DiffChange::Added {
                line: new_line,
                text,
            });
        } else if let Some(text) = diff_line.strip_prefix('-') {
            old_line += 1;
            f(DiffChange::Deleted {
                line: old_line,
                text,
            });
        } else {
            new_line += 1;
            old_line += 1;
        }
    }
}

/// Returns true only if `line` (1-based, new-side) is an **added** (`+`) line in the diff.
fn line_is_added(diff: &str, line: u32) -> bool {
    let mut found = false;
    each_diff_change(diff, |row| {
        if let DiffChange::Added { line: n, .. } = row {
            if n == line {
                found = true;
            }
        }
    });
    found
}

/// Returns true only if `line` (1-based, old-side) is a **deleted** (`-`) line in the diff.
fn line_is_deleted(diff: &str, line: u32) -> bool {
    let mut found = false;
    each_diff_change(diff, |row| {
        if let DiffChange::Deleted { line: n, .. } = row {
            if n == line {
                found = true;
            }
        }
    });
    found
}

fn diff_has_change(diff: &str) -> bool {
    let mut found = false;
    each_diff_change(diff, |_| found = true);
    found
}

fn changed_lines_matching(diff: &str, needle: &str, added: bool) -> Vec<u32> {
    let mut hits = Vec::new();
    each_diff_change(diff, |row| match row {
        DiffChange::Added { line, text } if added && text.contains(needle) => hits.push(line),
        DiffChange::Deleted { line, text } if !added && text.contains(needle) => hits.push(line),
        _ => {}
    });
    hits
}

/// Returns the new-side line number of the first added line containing `needle`, or None.
fn find_needle_in_added_lines(diff: &str, needle: &str) -> Option<u32> {
    changed_lines_matching(diff, needle, true).first().copied()
}

/// Returns the old-side line number of the first deleted line containing `needle`, or None.
fn find_needle_in_deleted_lines(diff: &str, needle: &str) -> Option<u32> {
    changed_lines_matching(diff, needle, false).first().copied()
}

/// True when `line` is a new-side line (added or context). A context line that
/// shares its number with an old-side deletion is still unchanged code.
fn line_on_new_side(diff: &str, line: u32) -> bool {
    if line == 0 {
        return false;
    }
    let mut new_line: u32 = 0;
    let mut found = false;
    for diff_line in diff.lines() {
        if let Some(rest) = diff_line.strip_prefix("@@") {
            let (_, new_start) = hunk_side_cursors(rest);
            new_line = new_start;
            continue;
        }
        if diff_line.starts_with("+++") || diff_line.starts_with("---") || is_diff_noise(diff_line)
        {
            continue;
        }
        if diff_line.starts_with('-') && !diff_line.starts_with("---") {
            continue;
        }
        new_line += 1;
        if new_line == line {
            found = true;
        }
    }
    found
}

/// Anchor only on the cited line when that line itself was added or deleted.
/// Do not move the anchor onto a different line. A new-side context line is
/// rejected even if the same number is also an old-side deletion.
fn locate_changed_line(diff: &str, line: u32, _needle: Option<&str>) -> Option<ChangedAnchor> {
    if line > 0 && line_is_added(diff, line) {
        return Some(ChangedAnchor {
            line,
            side: "RIGHT",
        });
    }
    if line > 0 && line_is_deleted(diff, line) && !line_on_new_side(diff, line) {
        return Some(ChangedAnchor { line, side: "LEFT" });
    }
    None
}

/// Keep `start_line` only when every line in the range is a change on `side`.
/// Otherwise the GitHub thread highlights unchanged lines next to the edit.
fn narrow_start_line(diff: &str, side: &str, start: Option<u32>, end: u32) -> Option<u32> {
    let start = start.filter(|&s| s > 0 && s < end)?;
    let all_changed = (start..=end).all(|l| {
        if side == "LEFT" {
            line_is_deleted(diff, l)
        } else {
            line_is_added(diff, l)
        }
    });
    if all_changed {
        Some(start)
    } else {
        None
    }
}

fn fetch_pr_file_patches(
    cwd: &Path,
    owner: &str,
    name: &str,
    pr: u64,
) -> Result<std::collections::HashMap<String, String>> {
    let endpoint = format!("repos/{owner}/{name}/pulls/{pr}/files?per_page=100");
    let output = Command::new("gh")
        .args(["api", "--paginate", &endpoint])
        .current_dir(cwd)
        .output()
        .context("gh api pull files")?;
    if !output.status.success() {
        bail!(
            "gh api pull files failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let v: Value = serde_json::from_slice(&output.stdout).context("parse pull files")?;
    let mut map = std::collections::HashMap::new();
    let arr = if let Some(a) = v.as_array() {
        a.clone()
    } else {
        // paginate may concatenate — try as single array only
        bail!("unexpected pull files JSON shape");
    };
    for file in arr {
        let path = file
            .get("filename")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if path.is_empty() {
            continue;
        }
        if let Some(patch) = file.get("patch").and_then(|x| x.as_str()) {
            map.insert(path, patch.to_string());
        }
    }
    Ok(map)
}

fn fetch_pr_head_oid(cwd: &Path, owner: &str, name: &str, pr: u64) -> Result<Option<String>> {
    let endpoint = format!("repos/{owner}/{name}/pulls/{pr}");
    let output = Command::new("gh")
        .args(["api", &endpoint, "-q", ".head.sha"])
        .current_dir(cwd)
        .output()
        .context("gh api pull head")?;
    if !output.status.success() {
        return Ok(None);
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() || sha == "null" {
        Ok(None)
    } else {
        Ok(Some(sha))
    }
}

fn git_show_file(cwd: &Path, oid: &str, path: &str) -> Result<String> {
    let output = Command::new("git")
        .args(["show", &format!("{oid}:{path}")])
        .current_dir(cwd)
        .output()
        .context("git show")?;
    if !output.status.success() {
        bail!(
            "git show {oid}:{path}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn resolve_oid(cwd: &Path, rev: &str) -> Result<String> {
    if rev.len() >= 40 && rev.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(rev.to_string());
    }
    let output = Command::new("git")
        .args(["rev-parse", rev])
        .current_dir(cwd)
        .output()
        .context("git rev-parse")?;
    if !output.status.success() {
        bail!(
            "git rev-parse {rev}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn resolve_pr(
    cwd: &Path,
    pr_arg: Option<&str>,
) -> Result<(Option<u64>, Option<String>, Option<String>)> {
    if !command_exists("gh") {
        return Ok((None, None, None));
    }
    let mut args = vec![
        "pr".into(),
        "view".into(),
        "--json".into(),
        "number,url,headRefOid".into(),
    ];
    if let Some(pr) = pr_arg {
        args.insert(2, pr.to_string());
    }
    let output = Command::new("gh").args(&args).current_dir(cwd).output();
    let Ok(output) = output else {
        return Ok((None, None, None));
    };
    if !output.status.success() {
        return Ok((None, None, None));
    }
    let v: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    let number = v.get("number").and_then(|n| n.as_u64());
    let url = v.get("url").and_then(|u| u.as_str()).map(|s| s.to_string());
    let head = v
        .get("headRefOid")
        .and_then(|h| h.as_str())
        .map(|s| s.to_string());
    Ok((number, url, head))
}

fn normalize_repo_name(repo: &str, cwd: &Path) -> Result<String> {
    if repo.contains('/') && !repo.contains(' ') {
        return Ok(repo.to_string());
    }
    if command_exists("gh") {
        let output = Command::new("gh")
            .args([
                "repo",
                "view",
                "--json",
                "nameWithOwner",
                "-q",
                ".nameWithOwner",
            ])
            .current_dir(cwd)
            .output();
        if let Ok(output) = output {
            if output.status.success() {
                let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !name.is_empty() {
                    return Ok(name);
                }
            }
        }
    }
    Ok(repo.to_string())
}

fn split_repo(repo: &str) -> Result<(String, String)> {
    let mut parts = repo.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if owner.is_empty() || name.is_empty() || parts.next().is_some() {
        bail!("repo must be owner/name, got {repo}");
    }
    Ok((owner.into(), name.into()))
}

fn ensure_gh() -> Result<()> {
    if !command_exists("gh") {
        bail!("gh CLI not found — required to post PR review comments");
    }
    Ok(())
}

fn command_exists(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_tag_appended() {
        assert_eq!(ensure_ai_tag("hi"), format!("hi\n\n{AI_AGENT_TAG}"));
        assert_eq!(
            ensure_ai_tag(&format!("hi\n\n{AI_AGENT_TAG}")),
            format!("hi\n\n{AI_AGENT_TAG}")
        );
    }

    #[test]
    fn normalize_fix_options_cases() {
        // 0 options → unchanged empty, proposed_fix untouched
        let mut pf = "keep".to_string();
        let mut opts: Vec<String> = vec![];
        normalize_fix_options(&mut pf, &mut opts);
        assert_eq!(pf, "keep");
        assert!(opts.is_empty());

        // 1 option + empty proposed_fix → promoted, opts cleared
        let mut pf = String::new();
        let mut opts = vec!["only fix".to_string()];
        normalize_fix_options(&mut pf, &mut opts);
        assert_eq!(pf, "only fix");
        assert!(opts.is_empty());

        // 1 option + existing proposed_fix → opts cleared, proposed_fix untouched
        let mut pf = "existing".to_string();
        let mut opts = vec!["ignored".to_string()];
        normalize_fix_options(&mut pf, &mut opts);
        assert_eq!(pf, "existing");
        assert!(opts.is_empty());

        // 2+ options → unchanged
        let mut pf = String::new();
        let mut opts = vec!["a".to_string(), "b".to_string()];
        normalize_fix_options(&mut pf, &mut opts);
        assert_eq!(opts, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn severity_via_scan_norm() {
        assert_eq!(normalize_severity("high"), "critical");
        assert_eq!(normalize_severity("medium"), "warning");
        assert_eq!(normalize_severity("low"), "suggestion");
        assert_eq!(normalize_severity("info"), "suggestion");
        assert_eq!(normalize_severity("critical"), "critical");
        assert_eq!(normalize_severity("suggestion"), "suggestion");
    }

    #[test]
    fn diff_changed_line_detect() {
        // @@ -10,3 +10,4 @@
        //  context  → new=10, old=10 (context)
        // -old      → old=11 (deleted)
        // +new      → new=11 (added)
        //  more     → new=12, old=12 (context)
        let patch = "@@ -10,3 +10,4 @@\n context\n-old\n+new\n more\n";

        assert!(line_is_added(patch, 11)); // "+new" is added at new-side line 11
        assert!(!line_is_added(patch, 10)); // context line — not added
        assert!(!line_is_added(patch, 12)); // context line — not added
        assert!(!line_is_added(patch, 99)); // out of range

        assert!(line_is_deleted(patch, 11)); // "-old" is deleted at old-side line 11
        assert!(!line_is_deleted(patch, 10)); // context line — not deleted
        assert!(!line_is_deleted(patch, 99)); // out of range
    }

    #[test]
    fn diff_needle_in_added_lines() {
        let patch = "@@ -1,2 +1,3 @@\n context\n+added_fn()\n-removed\n";
        // "+added_fn()" → new-side line 2
        assert_eq!(find_needle_in_added_lines(patch, "added_fn"), Some(2));
        assert_eq!(find_needle_in_added_lines(patch, "removed"), None); // on deleted line
        assert_eq!(find_needle_in_added_lines(patch, "missing"), None);
    }

    #[test]
    fn diff_needle_in_deleted_lines() {
        let patch = "@@ -1,2 +1,3 @@\n context\n+added_fn()\n-removed_fn()\n";
        // "-removed_fn()" → old-side line 2
        assert_eq!(find_needle_in_deleted_lines(patch, "removed_fn"), Some(2));
        assert_eq!(find_needle_in_deleted_lines(patch, "added_fn"), None); // on added line
        assert_eq!(find_needle_in_deleted_lines(patch, "missing"), None);
    }

    #[test]
    fn no_newline_marker_does_not_shift_added_line() {
        let patch = "@@ -1,2 +1,2 @@\n ctx\n\\ No newline at end of file\n+added\n";
        assert!(line_is_added(patch, 2));
        assert!(!line_is_added(patch, 3));
    }

    #[test]
    fn locate_changed_line_rejects_context_and_ambiguous_needle() {
        let patch = "@@ -10,3 +10,4 @@\n context\n-old\n+new\n more\n";
        assert!(locate_changed_line(patch, 10, None).is_none());
        assert!(locate_changed_line(patch, 12, None).is_none());
        let hit = locate_changed_line(patch, 11, None).unwrap();
        assert_eq!((hit.side, hit.line), ("RIGHT", 11));

        let del_only = "@@ -2,2 +2,1 @@\n keep\n-gone\n";
        assert!(locate_changed_line(del_only, 2, None).is_none());
        assert_eq!(
            locate_changed_line(del_only, 3, None).map(|h| h.side),
            Some("LEFT")
        );

        let two = "@@ -1,0 +1,2 @@\n+foo()\n+foo_bar()\n";
        // Do not move an off-diff line onto a different changed line.
        assert!(locate_changed_line(two, 99, Some("foo_bar")).is_none());

        // New line 6 is context. Old line 6 is a deletion. The cited number is
        // the unchanged line, so it is not reviewed.
        let collision = "@@ -5,4 +5,3 @@\n context\n-deleted\n context\n context\n";
        assert!(locate_changed_line(collision, 6, None).is_none());
    }

    #[test]
    fn narrow_start_line_drops_ranges_that_include_context() {
        let patch = "@@ -1,2 +1,3 @@\n ctx\n+a\n+b\n";
        assert_eq!(narrow_start_line(patch, "RIGHT", Some(1), 3), None);
        assert_eq!(narrow_start_line(patch, "RIGHT", Some(2), 3), Some(2));
    }

    #[test]
    fn out_of_diff_line_is_not_posted() {
        let mut report = empty_findings_report(None);
        let mut f = sample_finding();
        f.anchor.line = Some(10);
        f.anchor.line_resolved = true;
        f.anchor.in_diff = Some(false);
        f.include = Some(true);
        f.comment_body = Some("about unchanged code".into());
        report.findings.push(f);
        let payloads = build_comment_payloads(&mut report, false).unwrap();
        assert!(payloads.api_comments.is_empty());
        assert!(payloads.body_fallbacks.is_empty());
        assert_eq!(report.findings[0].status, "skipped");
    }

    #[test]
    fn changed_line_posts_inline() {
        let mut report = empty_findings_report(None);
        let mut f = sample_finding();
        f.anchor.line = Some(11);
        f.anchor.start_line = None;
        f.anchor.line_resolved = true;
        f.anchor.in_diff = Some(true);
        f.anchor.side = "RIGHT".into();
        f.include = Some(true);
        f.comment_body = Some("on the edit".into());
        report.findings.push(f);
        let payloads = build_comment_payloads(&mut report, false).unwrap();
        assert_eq!(payloads.api_comments.len(), 1);
        assert_eq!(payloads.api_comments[0]["line"], 11);
        assert!(payloads.api_comments[0].get("subject_type").is_none());
    }

    #[test]
    fn finding_without_a_changed_line_is_not_posted() {
        let mut report = empty_findings_report(None);
        let mut unchanged = sample_finding();
        unchanged.id = "F1".into();
        unchanged.anchor.line = None;
        unchanged.anchor.line_resolved = false;
        unchanged.anchor.in_diff = Some(false);
        unchanged.include = Some(true);
        unchanged.comment_body = Some("whole file".into());
        let mut changed_file = sample_finding();
        changed_file.id = "F2".into();
        changed_file.anchor.line = None;
        changed_file.anchor.line_resolved = false;
        changed_file.anchor.in_diff = Some(true);
        changed_file.include = Some(true);
        changed_file.comment_body = Some("file changed".into());
        report.findings.push(unchanged);
        report.findings.push(changed_file);
        let payloads = build_comment_payloads(&mut report, false).unwrap();
        assert!(payloads.api_comments.is_empty());
        assert!(payloads.body_fallbacks.is_empty());
        assert_eq!(report.findings[0].status, "skipped");
        assert_eq!(report.findings[1].status, "skipped");
    }

    fn sample_finding() -> TriageFinding {
        TriageFinding {
            id: "F2".into(),
            number: 2,
            severity: "warning".into(),
            title: "caller include merge is dead code".into(),
            explanation: "Controller types params as GetReservationsParams.".into(),
            proposed_fix: String::new(),
            fix_options: vec!["A widen".into(), "B delete".into()],
            chosen_option: None,
            include: Some(true),
            source: "ai".into(),
            paths: vec!["src/data/hooks/use-reservations.ts".into()],
            anchor: Anchor {
                path: Some("src/data/hooks/use-reservations.ts".into()),
                line: Some(109),
                ..Default::default()
            },
            comment_body: Some("body".into()),
            status: "ready".into(),
            fail_reason: None,
            needle: None,
            ask_log: Vec::new(),
        }
    }

    #[test]
    fn ask_answer_only_leaves_finding_and_decision_intact() {
        let mut f = sample_finding();
        let (answer, changed) = apply_ask_revision(
            &mut f,
            "orders always in same payload — not necessary?",
            r#"{"answer":"Right — merge is unreachable, finding stands as dead code only."}"#,
        );
        assert!(answer.starts_with("Right —"));
        assert!(!changed);
        assert_eq!(f.title, "caller include merge is dead code");
        assert_eq!(f.include, Some(true));
        assert_eq!(f.status, "ready");
        assert_eq!(f.ask_log.len(), 1);
        assert_eq!(f.ask_log[0].answer, answer);
    }

    #[test]
    fn ask_revision_resets_decision_when_fields_change() {
        let mut f = sample_finding();
        let (answer, changed) = apply_ask_revision(
            &mut f,
            "q",
            r#"{"answer":"You are right.","explanation":"Merge is reachable via list params.","line":110}"#,
        );
        assert_eq!(answer, "You are right.");
        assert!(changed);
        assert_eq!(f.explanation, "Merge is reachable via list params.");
        assert_eq!(f.anchor.line, Some(110));
        assert_eq!(f.include, None);
        assert_eq!(f.status, "pending");
        assert!(f.comment_body.is_none());
    }

    #[test]
    fn ask_echoed_same_values_is_not_a_change() {
        let mut f = sample_finding();
        let (_, changed) = apply_ask_revision(
            &mut f,
            "q",
            r#"{"answer":"Stands.","title":"caller include merge is dead code","line":109}"#,
        );
        assert!(!changed);
        assert_eq!(f.status, "ready");
    }

    #[test]
    fn ask_plain_text_reply_lands_on_explanation() {
        let mut f = sample_finding();
        let (answer, changed) = apply_ask_revision(&mut f, "q", "  no json here  ");
        assert_eq!(answer, "no json here");
        assert!(changed);
        assert!(f.explanation.contains("Clarification:\nno json here"));
        assert_eq!(f.status, "pending");
    }

    #[test]
    fn draft_key_matches_equivalent_payloads() {
        // REST-shaped payload vs the draft echoed back by the reviews API
        let payload = json!({
            "path": "a.ts", "side": "RIGHT", "line": 10, "body": "x  ",
            "start_line": 8, "start_side": "RIGHT"
        });
        let echoed = json!({"path": "a.ts", "line": 10, "body": "x", "side": "RIGHT"});
        assert_eq!(draft_key(&payload), draft_key(&echoed));

        // File-level comment: no line on either side → 0
        let file_payload = json!({"path": "a.ts", "body": "x", "subject_type": "file"});
        let file_echoed = json!({"path": "a.ts", "body": "x"});
        assert_eq!(draft_key(&file_payload), draft_key(&file_echoed));

        // Different body / line / path must not collide
        assert_ne!(
            draft_key(&payload),
            draft_key(&json!({"path":"a.ts","line":11,"body":"x"}))
        );
        assert_ne!(
            draft_key(&payload),
            draft_key(&json!({"path":"b.ts","line":10,"body":"x"}))
        );
        assert_ne!(
            draft_key(&payload),
            draft_key(&json!({"path":"a.ts","line":10,"body":"y"}))
        );
        assert_ne!(draft_key(&file_payload), draft_key(&payload));
    }

    fn empty_findings_report(summary: Option<ProbePrSummary>) -> FindingsReport {
        FindingsReport {
            version: 1,
            repo: "test/repo".into(),
            mode: "local".into(),
            pr_number: None,
            pr_url: None,
            head_oid: "abc".into(),
            base_ref: "main".into(),
            eval_path: None,
            pack_path: None,
            scan_path: None,
            plan_path: None,
            review: ReviewMeta::default(),
            pr_summary: summary,
            findings: Vec::new(),
        }
    }

    #[test]
    fn promote_summary_concerns_adds_anchored_skips_limits_and_dupes() {
        use crate::agent_runner::SummaryConcern;
        use std::time::{SystemTime, UNIX_EPOCH};

        let summary = ProbePrSummary {
            purpose: "p".into(),
            architecture: "a".into(),
            good_points: vec![],
            bad_points: vec![
                SummaryConcern {
                    text: "Dual-path render gate is subtle".into(),
                    path: Some("src/FormBody.tsx".into()),
                    line: Some(40),
                    severity: Some("warning".into()),
                    title: Some("Dual-path render gate".into()),
                    proposed_fix: Some("Simplify condition".into()),
                },
                SummaryConcern {
                    text: "Legacy string concern".into(),
                    path: None,
                    line: None,
                    severity: None,
                    title: None,
                    proposed_fix: None,
                },
                SummaryConcern {
                    text: "eslint-disable context easy to miss".into(),
                    path: Some("src/ViewSections.tsx".into()),
                    line: Some(88),
                    severity: Some("suggestion".into()),
                    title: Some("eslint-disable context".into()),
                    proposed_fix: None,
                },
            ],
            review_limits: vec!["E2E pack truncated".into()],
            diagram: String::new(),
            table: String::new(),
        };

        let mut report = empty_findings_report(Some(summary));
        // Existing reviewer finding covers the ViewSections concern (near line + title).
        report.findings.push(TriageFinding {
            id: "F1".into(),
            number: 1,
            severity: "suggestion".into(),
            title: "eslint-disable context".into(),
            explanation: "eslint-disable context easy to miss".into(),
            proposed_fix: String::new(),
            fix_options: Vec::new(),
            chosen_option: None,
            include: None,
            source: "ai.reviewer".into(),
            paths: vec!["src/ViewSections.tsx".into()],
            anchor: Anchor {
                path: Some("src/ViewSections.tsx".into()),
                side: "RIGHT".into(),
                start_line: Some(90),
                line: Some(90),
                line_resolved: false,
                line_text: None,
                in_diff: None,
            },
            comment_body: None,
            status: "pending".into(),
            fail_reason: None,
            needle: None,
            ask_log: Vec::new(),
        });

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("scrutiny-promote-{nanos}.json"));
        write_json_pretty(&path, &report).unwrap();

        let (out, _) = promote_summary_concerns(&path).unwrap();
        let _ = fs::remove_file(&path);

        // Existing F1 + one promoted FormBody concern.
        // Unanchored skipped; ViewSections near-dupe skipped; review_limits never findings.
        assert_eq!(out.findings.len(), 2);
        assert_eq!(out.findings[0].source, "ai.reviewer");
        assert_eq!(out.findings[1].source, "ai.summary");
        assert_eq!(out.findings[1].title, "Dual-path render gate");
        assert_eq!(out.findings[1].severity, "warning");
        assert_eq!(
            out.findings[1].anchor.path.as_deref(),
            Some("src/FormBody.tsx")
        );
        assert_eq!(out.findings[1].anchor.line, Some(40));
        assert_eq!(out.findings[1].proposed_fix, "Simplify condition");
        assert!(!out
            .findings
            .iter()
            .any(|f| f.explanation.contains("E2E pack truncated")));
    }

    #[test]
    fn triage_accept_suggested_posts_every_finding() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let mk = |id: &str, number: u32, options: Vec<String>| TriageFinding {
            id: id.into(),
            number,
            severity: "warning".into(),
            title: format!("Title {id}"),
            explanation: "Why".into(),
            proposed_fix: "Fix it".into(),
            fix_options: options,
            chosen_option: None,
            include: None,
            source: "ai.reviewer".into(),
            paths: vec!["src/a.rs".into()],
            anchor: Anchor {
                path: Some("src/a.rs".into()),
                side: "RIGHT".into(),
                start_line: None,
                line: Some(10),
                line_resolved: false,
                line_text: None,
                in_diff: None,
            },
            comment_body: None,
            status: "pending".into(),
            fail_reason: None,
            needle: None,
            ask_log: Vec::new(),
        };

        let mut report = empty_findings_report(None);
        report.findings = vec![
            mk("F1", 1, vec!["Use guard clause".into()]),
            mk("F2", 2, vec![]),
        ];
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("scrutiny-triage-post-{nanos}.json"));
        write_json_pretty(&path, &report).unwrap();

        let (out, _) = run_findings_triage(&path, None, None, true).unwrap();
        let _ = fs::remove_file(&path);

        assert!(out.findings.iter().all(|f| f.include == Some(true)));
        assert!(out.findings.iter().all(|f| f.status == "ready"));
        let with_option = out.findings.iter().find(|f| f.id == "F1").unwrap();
        assert_eq!(
            with_option.chosen_option.as_deref(),
            Some("Use guard clause")
        );
        assert!(with_option
            .comment_body
            .as_deref()
            .unwrap()
            .contains("Use guard clause"));
        let plain = out.findings.iter().find(|f| f.id == "F2").unwrap();
        assert!(plain.chosen_option.is_none());
        assert!(plain.comment_body.as_deref().unwrap().contains("Fix it"));
    }

    #[test]
    fn promote_summary_concerns_noop_without_summary() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let report = empty_findings_report(None);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("scrutiny-promote-empty-{nanos}.json"));
        write_json_pretty(&path, &report).unwrap();
        let (out, _) = promote_summary_concerns(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert!(out.findings.is_empty());
    }
}
