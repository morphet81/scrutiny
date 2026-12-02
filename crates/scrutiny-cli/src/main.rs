use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use scrutiny_core::run_probe_stack;
use scrutiny_core::{ensure_config, find_shipped_default, git::ensure_git_repo, load_config_from};
use scrutiny_core::{
    load_plan_answers, partition_pack_paths, prepare_artifacts, resolve_parley_fixes_path,
    run_adjudicate, run_agent_prompt, run_bench, run_cleanup, run_eval, run_findings_init,
    run_findings_resolve, run_findings_triage, run_findings_validate, run_forge, run_forge_all,
    run_forge_brief, run_forge_context, run_forge_fetch, run_forge_plan_write, run_info, run_map,
    run_pack, run_pack_shard, run_parley, run_parley_fetch, run_parley_plan_write,
    run_parley_reply, run_parley_stack, run_plan_confirm, run_plan_write, run_post_comments,
    run_pr, run_ready, run_ready_stack, run_review, run_review_session_write, run_scan,
    run_skills_install, AgentPromptInput, BenchArm, BenchCmdInput, BenchWorkload, CleanupCmdInput,
    EvalInput, FindingsInitInput, ForgeAllInput, ForgeCmdInput, ForgeFetchInput,
    ForgePlanWriteInput, InfoCmdInput, ParleyAnswers, ParleyCmdInput, ParleyFetchInput,
    ParleyPlanWriteInput, ParleyReplyInput, ParleyStackInput, PlanConfirmInput, PlanWriteInput,
    PostCommentsInput, PrCmdInput, ProbeStackInput, ReadyCmdInput, ReadyStackInput, ReviewCmdInput,
    ReviewSessionWriteInput, SkillsInstallInput,
};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(
    name = "scrutiny",
    version,
    disable_version_flag = true,
    about = "PR complexity eval + forge ticket implement helpers",
    help_template = "\
{about-with-newline}
Main commands:
  probe   Orchestrate full probe: analyze → plan → headless agents → triage → post
  forge   Jira URLs → assign / In Progress / worktree / tab / implement (`--here` = cwd)
  cleanup Forge tab teardown, or `--agents` to close leftover agent panes
  info    Show colorful Jira ticket summary (+ related GitHub PRs)
  parley  Address unresolved PR review comments: fetch → fix agents → commit/push → reply
  ready   Resolve threads, mark PR ready, nominate reviewers, Jira In Review (`stack` [N])
  bench   Token-usage compare: cli vs skill vs skill+caveman (probe and/or forge)

{usage-heading} {usage}

{all-args}{after-help}"
)]
struct Cli {
    /// Print version
    #[arg(short = 'v', short_alias = 'V', long = "version", action = clap::ArgAction::Version)]
    version: Option<bool>,
    /// Accept suggested/default answers for every prompt (global)
    #[arg(short = 'y', long = "yes", global = true, default_value_t = false)]
    yes: bool,
    #[command(subcommand)]
    cmd: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Colorful Jira ticket summary (description, custom text fields, related PRs)
    Info {
        /// Working directory (git repo). Default: cwd
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Jira browse URL or key (default: detect from current branch)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
    /// Close sibling panes, delete this forge worktree + branch, close the tab
    /// (`--agents`: close leftover agent panes session-wide instead)
    Cleanup {
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Close leftover claude/cursor/agent/probe/parley panes across the session
        #[arg(long)]
        agents: bool,
    },
    /// Evaluate change complexity vs base branch; write eval JSON; print path
    Eval {
        /// Working directory (git repo). Default: cwd
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Override base ref (PR mode)
        #[arg(long)]
        base: Option<String>,
        /// Override head ref (default HEAD)
        #[arg(long)]
        head: Option<String>,
        /// AI client key for suggested plan (cursor|claude|codex)
        #[arg(long)]
        client: Option<String>,
        /// PR number/URL → artifacts under `.scrutiny/<pr>/` (else `local` or infer)
        #[arg(long)]
        pr: Option<String>,
    },
    /// Build change map from an eval JSON; write map JSON; print path
    Map {
        /// Path to eval JSON from `scrutiny eval`
        #[arg(long)]
        eval: PathBuf,
        /// Working directory (git repo). Default: cwd
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Pack diffs + symbol slices + doc digests for AI; write pack JSON; print path
    Pack {
        #[arg(long)]
        map: PathBuf,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Per-reviewer-bucket pack shard (full max_chars budget) for the given paths
    PackShard {
        #[arg(long)]
        map: PathBuf,
        #[arg(long)]
        paths: String,
        #[arg(long)]
        label: u32,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Deterministic scan → caveman-shaped findings JSON; print path
    Scan {
        #[arg(long)]
        map: PathBuf,
        #[arg(long)]
        pack: Option<PathBuf>,
        #[arg(long)]
        eval: Option<PathBuf>,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Interactively confirm plan knobs (all in one stdin session); print answers JSON path.
    /// With `-y` / `--yes`, accept the suggested plan without prompting.
    PlanConfirm {
        #[arg(long)]
        eval: PathBuf,
        #[arg(long)]
        client: Option<String>,
        #[arg(long)]
        spawn_mode: Option<String>,
        /// Skip stdin; pass PlanAnswers JSON
        #[arg(long)]
        from_json: Option<String>,
    },
    /// Write confirmed plan.json (includes skip_ai); print path
    PlanWrite {
        #[arg(long)]
        eval: PathBuf,
        #[arg(long)]
        map: Option<PathBuf>,
        #[arg(long)]
        pack: Option<PathBuf>,
        #[arg(long)]
        scan: Option<PathBuf>,
        #[arg(long)]
        client: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, action = clap::ArgAction::Set, value_parser = parse_bool_arg)]
        security: Option<bool>,
        #[arg(long, action = clap::ArgAction::Set, value_parser = parse_bool_arg)]
        performance: Option<bool>,
        #[arg(long, action = clap::ArgAction::Set, value_parser = parse_bool_arg)]
        error_handling: Option<bool>,
        #[arg(long)]
        reviewers: Option<u32>,
        #[arg(long)]
        evangelists: Option<u32>,
        #[arg(long)]
        spawn_mode: Option<String>,
        /// Path to plan-answers JSON from plan-confirm
        #[arg(long)]
        answers: Option<PathBuf>,
        /// Alternate: pass a JSON object with plan-write fields (or PlanAnswers)
        #[arg(long)]
        from_json: Option<String>,
    },
    /// Orchestrate full probe: analyze → plan → headless agents → triage → post
    ///
    /// `scrutiny probe stack [N]` probes every open PR in the current `gh stack`
    /// (optionally after `gh stack checkout N`). Plan knobs are prompted once on
    /// the first PR and reused; triage runs after all reviews complete.
    #[command(hide = true)]
    Probe {
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// PR URL or number (else open PR for current branch via `gh pr view`, else local diff)
        #[arg(long)]
        pr: Option<String>,
        /// Positional: PR URL/number, or `stack` [N] for gh stack mode
        #[arg(num_args = 0..)]
        rest: Vec<String>,
        #[arg(long)]
        client: Option<String>,
        /// team (default) | isolated
        #[arg(long)]
        spawn_mode: Option<String>,
        #[arg(long)]
        from_json: Option<String>,
        #[arg(long, default_value_t = false)]
        skip_agents: bool,
        /// Auto-post every finding to the related PR; no per-finding confirmation
        #[arg(long, default_value_t = false)]
        post: bool,
        #[arg(long)]
        event: Option<String>,
        /// Resume from AI review-report.json (skip eval/map/pack/scan/agents)
        #[arg(long, alias = "form-report")]
        from_report: Option<PathBuf>,
        /// Optional scan JSON when using --from-report (else empty findings shell)
        #[arg(long)]
        scan: Option<PathBuf>,
    },
    /// Token-usage compare: cli vs skill vs skill+caveman (Claude Code)
    Bench {
        /// probe | forge | both
        #[arg(long, default_value = "both")]
        workload: String,
        /// Comma-separated: cli,skill,skill-caveman
        #[arg(long, default_value = "cli,skill,skill-caveman")]
        arms: String,
        /// Working directory when not using --fixtures (default: cwd)
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Output directory (default: .scrutiny/bench/<timestamp>)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Claude model alias (default: sonnet)
        #[arg(long)]
        model: Option<String>,
        /// Probe PlanAnswers JSON
        #[arg(long)]
        from_json: Option<String>,
        /// Forge knobs JSON
        #[arg(long)]
        forge_from_json: Option<String>,
        /// Inline forge task text (with --fixtures default task used if omitted)
        #[arg(long)]
        forge_input: Option<String>,
        /// PR URL/number for probe (non-fixture runs)
        #[arg(long)]
        pr: Option<String>,
        /// Build disposable mini repos under --out (default: true)
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        fixtures: bool,
    },
    /// Install scrutiny skills via `npx skills add` (global or project)
    SkillsInstall {
        #[arg(long, short = 'g', default_value_t = false)]
        global: bool,
        #[arg(long, default_value = "*")]
        skill: String,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Partition pack paths across N reviewers; print JSON array of path arrays
    PackPartition {
        #[arg(long)]
        pack: PathBuf,
        #[arg(long)]
        reviewers: u32,
    },
    /// Print agent prompt text (isolated role or team lead) for paste/debug
    AgentPrompt {
        /// reviewer|evangelist|security|performance|error_handling|lead
        #[arg(long)]
        role: String,
        #[arg(long)]
        pack: PathBuf,
        /// Confirmed plan JSON (flags/counts). Optional — defaults analyses on.
        #[arg(long)]
        plan: Option<PathBuf>,
        /// Comma-separated paths for isolated role
        #[arg(long)]
        paths: Option<String>,
    },
    /// Record spawned probe agents; validate counts vs plan; print session path
    ProbeSessionWrite {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        pack: Option<PathBuf>,
        /// JSON array of {role,index,paths,findings_count} or {agents:[…]}
        #[arg(long)]
        from_json: String,
    },
    /// Interactive Post/Ignore triage for findings JSON; print path
    ///
    /// With `-y` / `--yes`, each finding takes the suggested menu default
    /// (first fix option, or Post).
    FindingsTriage {
        /// Findings JSON path (positional shorthand for --findings).
        #[arg(index = 1)]
        findings_pos: Option<PathBuf>,
        #[arg(long)]
        findings: Option<PathBuf>,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Address unresolved PR review comments: fetch → fix agents → commit/push → reply
    ///
    /// `scrutiny parley stack [N]` walks the current `gh stack` bottom→top:
    /// rebase onto parent, `gh pr view` + skip if no unresolved comments,
    /// else parley with local commit (no push), `gh stack rebase`, then ask
    /// before `gh stack push`. Fully autonomous knobs.
    #[command(hide = true)]
    Parley {
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// PR URL or number (else current branch PR)
        #[arg(long)]
        pr: Option<String>,
        /// Positional: PR URL/number, or `stack` [N] for gh stack mode
        #[arg(num_args = 0..)]
        rest: Vec<String>,
        #[arg(long)]
        client: Option<String>,
        /// isolated (default) | team
        #[arg(long)]
        spawn_mode: Option<String>,
        /// Skip menus; pass ParleyAnswers JSON
        #[arg(long)]
        from_json: Option<String>,
        /// Fetch + plan only (no headless agents)
        #[arg(long, default_value_t = false)]
        skip_agents: bool,
        /// Skip commit/push/reply
        #[arg(long, default_value_t = false)]
        skip_ship: bool,
    },
    /// Create a PR: suggest title + description from ticket → confirm/edit → gh pr create
    Pr {
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Ticket URL / key / number (else infer from branch, else prompt)
        #[arg(long)]
        ticket: Option<String>,
        /// Positional alias for --ticket
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
        /// Force ticket source (jira|github|gitlab|inline)
        #[arg(long)]
        source: Option<String>,
        /// Create a ready PR instead of the default draft
        #[arg(long, default_value_t = false)]
        ready: bool,
    },
    /// Resolve review threads, mark the PR ready, nominate reviewers, move Jira to In Review
    ///
    /// `scrutiny ready stack [N]` does that for every open PR in the current `gh stack`
    /// (optionally after `gh stack checkout N`, then restores your branch).
    Ready {
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// PR URL or number (else current branch PR)
        #[arg(long)]
        pr: Option<String>,
        /// Positional alias for --pr
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
        /// Jira key or URL (else infer from branch, then PR title/body)
        #[arg(long)]
        ticket: Option<String>,
    },
    /// Fetch unresolved PR review threads → parley-comments.json path
    ParleyFetch {
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        pr: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
    /// Write parley-plan.json from comments + answers
    ParleyPlanWrite {
        #[arg(long)]
        comments: PathBuf,
        #[arg(long)]
        from_json: String,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Adjudicate PR review comments and post selected replies
    ///
    /// With `-y` / `--yes`, post each agent-recommended response without prompting.
    Adjudicate {
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// PR URL or number (else current branch PR)
        #[arg(long)]
        pr: Option<String>,
        /// AI client key (cursor|claude|codex)
        #[arg(long)]
        client: Option<String>,
    },
    /// Post thread replies from parley-fixes.json
    ///
    /// No `--fixes`: `gh pr view` for current branch, then
    /// `.scrutiny/<pr>/parley-fixes.json`. Errors if the PR or file is missing.
    ParleyReply {
        /// parley-fixes.json (positional shorthand for --fixes)
        #[arg(index = 1)]
        fixes_pos: Option<PathBuf>,
        #[arg(long)]
        fixes: Option<PathBuf>,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// For each Jira URL: assign → In Progress → worktree + branch → tmux/zellij
    /// tab → implement with `[forge.all]` knobs.
    ///
    /// `scrutiny forge --here [ticket]` implements in the current folder
    /// (prompts unless `-y` / `--from-json`).
    Forge {
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Implement in the current working tree (no assign / worktree / tab)
        #[arg(long, default_value_t = false)]
        here: bool,
        /// URL, issue key/number, or description (`--here` only)
        #[arg(long)]
        input: Option<String>,
        /// Jira URLs/keys (multi-ticket), or ticket / description with `--here`
        #[arg(num_args = 0..)]
        rest: Vec<String>,
        #[arg(long, default_value_t = false)]
        inline: bool,
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        client: Option<String>,
        #[arg(long)]
        title: Option<String>,
        /// Skip menus; pass ForgeAnswers JSON (`--here` only)
        #[arg(long)]
        from_json: Option<String>,
    },
    /// Fetch ticket (jira|github|gitlab|inline) → ticket JSON path
    ForgeFetch {
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// URL, issue key/number, or description text
        #[arg(long)]
        input: Option<String>,
        /// Positional alias for --input
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
        /// Force source: jira|github|gitlab|inline
        #[arg(long)]
        source: Option<String>,
        /// Treat input as inline description
        #[arg(long, default_value_t = false)]
        inline: bool,
        #[arg(long)]
        client: Option<String>,
        #[arg(long)]
        title: Option<String>,
    },
    /// Write confirmed forge session plan JSON; print path
    ForgePlanWrite {
        #[arg(long)]
        ticket: PathBuf,
        #[arg(long)]
        client: String,
        #[arg(long)]
        model: String,
        #[arg(long)]
        approach: String,
        #[arg(long, action = clap::ArgAction::Set, value_parser = parse_bool_arg)]
        e2e: bool,
        #[arg(long)]
        agents: u32,
        #[arg(long)]
        testers: u32,
        #[arg(long)]
        reviewers: u32,
        #[arg(long)]
        evangelists: u32,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        from_json: Option<String>,
    },
    /// Keyword/context pack for forge agents; print path
    ForgeContext {
        #[arg(long)]
        ticket: PathBuf,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Caveman brief markdown (+ JSON) for subagent prompts; print JSON path
    ForgeBrief {
        #[arg(long)]
        ticket: PathBuf,
        #[arg(long)]
        session: Option<PathBuf>,
        #[arg(long)]
        context: Option<PathBuf>,
    },
    /// Seed findings triage JSON from scan; print path
    FindingsInit {
        #[arg(long)]
        scan: PathBuf,
        #[arg(long)]
        eval: Option<PathBuf>,
        #[arg(long)]
        pack: Option<PathBuf>,
        #[arg(long)]
        plan: Option<PathBuf>,
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// PR number or URL (else gh pr view for current branch)
        #[arg(long)]
        pr: Option<String>,
    },
    /// Verify/resolve line anchors against head blob; rewrite findings JSON
    FindingsResolve {
        #[arg(long)]
        findings: PathBuf,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        strict: bool,
    },
    /// Validate triage completeness before post
    FindingsValidate {
        #[arg(long)]
        findings: PathBuf,
    },
    /// Post included findings as a GitHub PR review (prompts for COMMENT/REQUEST_CHANGES/APPROVE)
    PostComments {
        #[arg(long)]
        findings: PathBuf,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        strict: bool,
        /// Skip interactive prompt (COMMENT|REQUEST_CHANGES|APPROVE)
        #[arg(long)]
        event: Option<String>,
    },
}

fn parse_bool_arg(s: &str) -> Result<bool, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "y" | "on" => Ok(true),
        "false" | "0" | "no" | "n" | "off" => Ok(false),
        other => Err(format!("expected true/false, got {other}")),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("scrutiny error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let yes = cli.yes;
    let shipped =
        find_shipped_default(&std::env::current_exe().unwrap_or_else(|_| PathBuf::from(".")));
    ensure_config(&shipped)?;
    match cli.cmd {
        Commands::Info { cwd, rest } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            let input = if rest.is_empty() {
                None
            } else {
                Some(rest.join(" "))
            };
            let key = run_info(InfoCmdInput { cwd, input })?;
            println!("{key}");
        }
        Commands::Cleanup { cwd, agents } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            if !agents {
                ensure_git_repo(&cwd)?;
            }
            run_cleanup(CleanupCmdInput {
                cwd,
                non_interactive: yes,
                agents,
            })?;
        }
        Commands::Eval {
            cwd,
            base,
            head,
            client,
            pr,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            prepare_artifacts(&cwd, pr.as_deref(), &[])?;
            let (_report, path) = run_eval(EvalInput {
                cwd,
                head,
                base,
                client,
            })?;
            println!("{}", path.display());
        }
        Commands::Map { eval, cwd } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            prepare_artifacts(&cwd, None, &[&eval])?;
            let (_report, path) = run_map(&eval, &cwd)?;
            println!("{}", path.display());
        }
        Commands::Pack { map, cwd } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            prepare_artifacts(&cwd, None, &[&map])?;
            let (_report, path) = run_pack(&map, &cwd)?;
            println!("{}", path.display());
        }
        Commands::PackShard {
            map,
            paths,
            label,
            cwd,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            prepare_artifacts(&cwd, None, &[&map])?;
            let paths: Vec<String> = paths
                .split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect();
            let (_report, path) = run_pack_shard(&map, &cwd, &paths, &label.to_string())?;
            println!("{}", path.display());
        }
        Commands::Scan {
            map,
            pack,
            eval,
            cwd,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            let mut hints: Vec<&std::path::Path> = vec![map.as_path()];
            if let Some(p) = &pack {
                hints.push(p.as_path());
            }
            if let Some(p) = &eval {
                hints.push(p.as_path());
            }
            prepare_artifacts(&cwd, None, &hints)?;
            let (_report, path) = run_scan(&map, pack.as_deref(), eval.as_deref(), &cwd)?;
            println!("{}", path.display());
        }
        Commands::PlanConfirm {
            eval,
            client,
            spawn_mode,
            from_json,
        } => {
            let cwd = std::env::current_dir().expect("cwd");
            ensure_git_repo(&cwd)?;
            prepare_artifacts(&cwd, None, &[eval.as_path()])?;
            let (_answers, path) = run_plan_confirm(PlanConfirmInput {
                eval_path: eval,
                client,
                spawn_mode,
                from_json,
                accept_suggested: yes,
            })?;
            println!("{}", path.display());
        }
        Commands::PlanWrite {
            eval,
            map,
            pack,
            scan,
            client,
            model,
            security,
            performance,
            error_handling,
            reviewers,
            evangelists,
            spawn_mode,
            answers,
            from_json,
        } => {
            let cwd = std::env::current_dir().expect("cwd");
            ensure_git_repo(&cwd)?;
            let mut hints = vec![eval.as_path()];
            if let Some(p) = &map {
                hints.push(p.as_path());
            }
            if let Some(p) = &pack {
                hints.push(p.as_path());
            }
            if let Some(p) = &scan {
                hints.push(p.as_path());
            }
            if let Some(p) = &answers {
                hints.push(p.as_path());
            }
            prepare_artifacts(&cwd, None, &hints)?;
            let mut input = resolve_plan_write_input(
                eval,
                map,
                pack,
                scan,
                client,
                model,
                security,
                performance,
                error_handling,
                reviewers,
                evangelists,
                answers,
                from_json,
            )?;
            if let Some(m) = spawn_mode {
                input.spawn_mode = m;
            }
            let (_plan, path) = run_plan_write(input)?;
            println!("{}", path.display());
        }
        Commands::Probe {
            cwd,
            pr,
            rest,
            client,
            spawn_mode,
            from_json,
            skip_agents,
            post,
            event,
            from_report,
            scan,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            // scrutiny probe stack [number]
            if pr.is_none() && rest.first().map(String::as_str) == Some("stack") {
                let stack_number = rest.get(1).and_then(|s| s.parse::<u64>().ok());
                ensure_git_repo(&cwd)?;
                let paths = run_probe_stack(ProbeStackInput {
                    cwd,
                    stack_number,
                    client,
                    spawn_mode,
                    from_json,
                    skip_agents,
                    auto_post: post,
                    event,
                    non_interactive: yes,
                })?;
                for p in paths {
                    println!("{}", p.display());
                }
                return Ok(());
            }
            let pr = pr.or_else(|| {
                if rest.is_empty() {
                    None
                } else {
                    Some(rest.join(" "))
                }
            });
            ensure_git_repo(&cwd)?;
            let result = run_review(ReviewCmdInput {
                cwd,
                pr,
                client,
                spawn_mode,
                from_json,
                skip_agents,
                auto_post: post,
                event,
                non_interactive: yes,
                from_report,
                scan_path: scan,
                skip_triage: false,
            })?;
            println!("{}", result.findings_path.display());
        }
        Commands::Bench {
            workload,
            arms,
            cwd,
            out,
            model,
            from_json,
            forge_from_json,
            forge_input,
            pr,
            fixtures,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            let out = out.unwrap_or_else(|| {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                cwd.join(".scrutiny").join("bench").join(format!("{secs}"))
            });
            let workload = BenchWorkload::parse(&workload)?;
            let arms: Result<Vec<BenchArm>, _> = arms
                .split(',')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(BenchArm::parse)
                .collect();
            let arms = arms?;
            if arms.is_empty() {
                anyhow::bail!("--arms must list at least one of cli,skill,skill-caveman");
            }
            if !fixtures {
                ensure_git_repo(&cwd)?;
            }
            let path = run_bench(BenchCmdInput {
                cwd,
                workload,
                arms,
                from_json,
                forge_from_json,
                forge_input,
                model,
                out,
                pr,
                use_fixtures: fixtures,
            })?;
            println!("{}", path.display());
        }
        Commands::SkillsInstall {
            global,
            skill,
            agent,
            source,
            cwd,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            prepare_artifacts(&cwd, None, &[])?;
            run_skills_install(SkillsInstallInput {
                cwd,
                global,
                skill,
                agent,
                yes,
                source,
            })?;
        }
        Commands::PackPartition { pack, reviewers } => {
            let cwd = std::env::current_dir().expect("cwd");
            prepare_artifacts(&cwd, None, &[pack.as_path()])?;
            let buckets = partition_pack_paths(&pack, reviewers)?;
            println!("{}", serde_json::to_string(&buckets)?);
        }
        Commands::AgentPrompt {
            role,
            pack,
            plan,
            paths,
        } => {
            let cwd = std::env::current_dir().expect("cwd");
            let mut hints = vec![pack.as_path()];
            if let Some(p) = &plan {
                hints.push(p.as_path());
            }
            prepare_artifacts(&cwd, None, &hints)?;
            let paths: Vec<String> = paths
                .map(|s| {
                    s.split(',')
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let text = run_agent_prompt(AgentPromptInput {
                role,
                pack_path: pack,
                plan_path: plan,
                paths,
            })?;
            println!("{text}");
        }
        Commands::ProbeSessionWrite {
            plan,
            pack,
            from_json,
        } => {
            let cwd = std::env::current_dir().expect("cwd");
            ensure_git_repo(&cwd)?;
            let mut hints = vec![plan.as_path()];
            if let Some(p) = &pack {
                hints.push(p.as_path());
            }
            prepare_artifacts(&cwd, None, &hints)?;
            let (_session, path) = run_review_session_write(ReviewSessionWriteInput {
                plan_path: plan,
                pack_path: pack,
                from_json,
            })?;
            println!("{}", path.display());
        }
        Commands::FindingsTriage {
            findings,
            findings_pos,
            cwd,
        } => {
            let findings = findings
                .or(findings_pos)
                .context("--findings <PATH> or positional path required")?;
            let cwd = cwd.or_else(|| std::env::current_dir().ok());
            if let Some(ref c) = cwd {
                prepare_artifacts(c, None, &[findings.as_path()])?;
            }
            let (_r, path) = run_findings_triage(&findings, cwd.as_deref(), None, yes)?;
            println!("{}", path.display());
        }
        Commands::Parley {
            cwd,
            pr,
            rest,
            client,
            spawn_mode,
            from_json,
            skip_agents,
            skip_ship,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;

            // scrutiny parley stack [number]
            if pr.is_none() && rest.first().map(String::as_str) == Some("stack") {
                let stack_number = rest.get(1).and_then(|s| s.parse::<u64>().ok());
                let paths = run_parley_stack(ParleyStackInput {
                    cwd,
                    stack_number,
                    client,
                    spawn_mode,
                    from_json,
                    skip_agents,
                    skip_ship,
                    non_interactive: yes,
                })?;
                for p in paths {
                    println!("{}", p.display());
                }
                return Ok(());
            }

            let pr = pr.or_else(|| {
                if rest.is_empty() {
                    None
                } else {
                    Some(rest.join(" "))
                }
            });
            let path = run_parley(ParleyCmdInput {
                cwd,
                pr,
                client,
                spawn_mode,
                from_json,
                non_interactive: yes,
                skip_agents,
                skip_ship,
                skip_push: false,
            })?;
            println!("{}", path.display());
        }
        Commands::Pr {
            cwd,
            ticket,
            rest,
            source,
            ready,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            let ticket = ticket.or_else(|| {
                if rest.is_empty() {
                    None
                } else {
                    Some(rest.join(" "))
                }
            });
            ensure_git_repo(&cwd)?;
            let path = run_pr(PrCmdInput {
                cwd,
                ticket,
                source,
                ready,
                non_interactive: yes,
            })?;
            println!("{}", path.display());
        }
        Commands::Ready {
            cwd,
            pr,
            rest,
            ticket,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            // scrutiny ready stack [number]
            if pr.is_none() && rest.first().map(String::as_str) == Some("stack") {
                let stack_number = rest.get(1).and_then(|s| s.parse::<u64>().ok());
                let paths = run_ready_stack(ReadyStackInput { cwd, stack_number })?;
                for p in paths {
                    println!("{}", p.display());
                }
                return Ok(());
            }
            let pr = pr.or_else(|| {
                if rest.is_empty() {
                    None
                } else {
                    Some(rest.join(" "))
                }
            });
            let path = run_ready(ReadyCmdInput {
                cwd,
                pr,
                ticket,
                branch_hint: None,
            })?;
            println!("{}", path.display());
        }
        Commands::ParleyFetch { cwd, pr, rest } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            let pr = pr.or_else(|| {
                if rest.is_empty() {
                    None
                } else {
                    Some(rest.join(" "))
                }
            });
            ensure_git_repo(&cwd)?;
            let (_file, path) = run_parley_fetch(ParleyFetchInput { cwd, pr })?;
            println!("{}", path.display());
        }
        Commands::ParleyPlanWrite {
            comments,
            from_json,
            cwd,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            prepare_artifacts(&cwd, None, &[comments.as_path()])?;
            let shipped =
                find_shipped_default(&std::env::current_exe().unwrap_or_else(|_| cwd.clone()));
            let cfg_path = ensure_config(&shipped)?;
            let cfg = load_config_from(&cfg_path, Some(&cwd))?;
            let answers: ParleyAnswers = serde_json::from_str(&from_json)
                .context("parse --from-json for parley-plan-write")?;
            let text = std::fs::read_to_string(&comments)
                .with_context(|| format!("read {}", comments.display()))?;
            let comments_file: scrutiny_core::parley::ParleyCommentsFile =
                serde_json::from_str(&text).context("parse parley-comments")?;
            let (_plan, path) = run_parley_plan_write(ParleyPlanWriteInput {
                comments: comments_file,
                comments_path: comments,
                answers,
                cfg,
            })?;
            println!("{}", path.display());
        }
        Commands::Adjudicate { cwd, pr, client } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            prepare_artifacts(&cwd, pr.as_deref(), &[])?;
            let path = run_adjudicate(scrutiny_core::AdjudicateInput {
                cwd,
                pr,
                client,
                yes,
            })?;
            println!("{}", path.display());
        }
        Commands::ParleyReply {
            fixes,
            fixes_pos,
            cwd,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            let fixes = resolve_parley_fixes_path(&cwd, fixes.or(fixes_pos))?;
            prepare_artifacts(&cwd, None, &[fixes.as_path()])?;
            let (result, path) = run_parley_reply(ParleyReplyInput {
                fixes_path: fixes,
                cwd,
            })?;
            eprintln!(
                "scrutiny parley-reply: posted {} reply(ies) ({} skipped)",
                result.posted, result.skipped
            );
            println!("{}", path.display());
        }
        Commands::Forge {
            cwd,
            here,
            input,
            rest,
            inline,
            source,
            client,
            title,
            from_json,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            if here {
                let input = input.or_else(|| {
                    if rest.is_empty() {
                        None
                    } else {
                        Some(rest.join(" "))
                    }
                });
                let path = run_forge(ForgeCmdInput {
                    cwd,
                    input,
                    inline,
                    source,
                    client,
                    title,
                    from_json,
                    non_interactive: yes,
                })?;
                println!("{}", path.display());
                return Ok(());
            }
            if rest.is_empty() {
                anyhow::bail!(
                    "forge needs at least one Jira URL or key \
                     (or pass --here to implement in the current folder)"
                );
            }
            let paths = run_forge_all(ForgeAllInput {
                cwd,
                tickets: rest,
                client,
            })?;
            for p in paths {
                println!("{}", p.display());
            }
        }
        Commands::ForgeFetch {
            cwd,
            input,
            rest,
            source,
            inline,
            client,
            title,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            prepare_artifacts(&cwd, None, &[])?;
            let input = input.or_else(|| {
                if rest.is_empty() {
                    None
                } else {
                    Some(rest.join(" "))
                }
            });
            let (_report, path) = run_forge_fetch(ForgeFetchInput {
                cwd,
                input,
                source,
                inline,
                client,
                title,
            })?;
            println!("{}", path.display());
        }
        Commands::ForgePlanWrite {
            ticket,
            client,
            model,
            approach,
            e2e,
            agents,
            testers,
            reviewers,
            evangelists,
            cwd,
            from_json,
        } => {
            let cwd_path = cwd
                .clone()
                .unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd_path)?;
            prepare_artifacts(&cwd_path, None, &[ticket.as_path()])?;
            let input = if let Some(raw) = from_json {
                let mut v: ForgePlanWriteInput =
                    serde_json::from_str(&raw).context("parse --from-json for forge-plan-write")?;
                if v.ticket_path.as_os_str().is_empty() {
                    v.ticket_path = ticket;
                }
                v
            } else {
                ForgePlanWriteInput {
                    ticket_path: ticket,
                    client,
                    model,
                    approach: approach.clone(),
                    e2e,
                    agents,
                    testers,
                    reviewers,
                    evangelists,
                    cwd,
                    spawn_mode: "single".into(),
                    use_playwright: false,
                    coverage_pct: 100,
                    tdd: approach.eq_ignore_ascii_case("tdd"),
                    tdd_plan_path: None,
                    figma_dir: None,
                }
            };
            let (_plan, path) = run_forge_plan_write(input)?;
            println!("{}", path.display());
        }
        Commands::ForgeContext { ticket, cwd } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            prepare_artifacts(&cwd, None, &[ticket.as_path()])?;
            let (_report, path) = run_forge_context(&ticket, &cwd)?;
            println!("{}", path.display());
        }
        Commands::ForgeBrief {
            ticket,
            session,
            context,
        } => {
            let cwd = std::env::current_dir().expect("cwd");
            ensure_git_repo(&cwd)?;
            let mut hints = vec![ticket.as_path()];
            if let Some(p) = &session {
                hints.push(p.as_path());
            }
            if let Some(p) = &context {
                hints.push(p.as_path());
            }
            prepare_artifacts(&cwd, None, &hints)?;
            let (_report, path) = run_forge_brief(&ticket, session.as_deref(), context.as_deref())?;
            println!("{}", path.display());
        }
        Commands::FindingsInit {
            scan,
            eval,
            pack,
            plan,
            cwd,
            pr,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            let mut hints = vec![scan.as_path()];
            if let Some(p) = &eval {
                hints.push(p.as_path());
            }
            if let Some(p) = &pack {
                hints.push(p.as_path());
            }
            if let Some(p) = &plan {
                hints.push(p.as_path());
            }
            prepare_artifacts(&cwd, pr.as_deref(), &hints)?;
            let (_report, path) = run_findings_init(FindingsInitInput {
                cwd,
                scan_path: scan,
                eval_path: eval,
                pack_path: pack,
                plan_path: plan,
                pr,
                pr_summary: None,
            })?;
            println!("{}", path.display());
        }
        Commands::FindingsResolve {
            findings,
            cwd,
            strict,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            prepare_artifacts(&cwd, None, &[findings.as_path()])?;
            let (_report, path) = run_findings_resolve(&findings, &cwd, strict)?;
            println!("{}", path.display());
        }
        Commands::FindingsValidate { findings } => {
            let cwd = std::env::current_dir().expect("cwd");
            prepare_artifacts(&cwd, None, &[findings.as_path()])?;
            let (_report, path) = run_findings_validate(&findings)?;
            println!("{}", path.display());
        }
        Commands::PostComments {
            findings,
            cwd,
            strict,
            event,
        } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
            ensure_git_repo(&cwd)?;
            prepare_artifacts(&cwd, None, &[findings.as_path()])?;
            let (result, path) = run_post_comments(PostCommentsInput {
                findings_path: findings,
                cwd,
                strict,
                event,
                accept_suggested: yes,
            })?;
            eprintln!(
                "scrutiny post-comments: posted {} comment(s) as {} → {}",
                result.posted_comments,
                result.event,
                path.display()
            );
            if let Some(url) = &result.html_url {
                eprintln!("  {url}");
            }
            if !result.failed.is_empty() {
                eprintln!(
                    "scrutiny post-comments: {} finding(s) failed to anchor",
                    result.failed.len()
                );
            }
            println!("{}", path.display());
        }
    }
    Ok(())
}

fn resolve_plan_write_input(
    eval: PathBuf,
    map: Option<PathBuf>,
    pack: Option<PathBuf>,
    scan: Option<PathBuf>,
    client: Option<String>,
    model: Option<String>,
    security: Option<bool>,
    performance: Option<bool>,
    error_handling: Option<bool>,
    reviewers: Option<u32>,
    evangelists: Option<u32>,
    answers: Option<PathBuf>,
    from_json: Option<String>,
) -> Result<PlanWriteInput> {
    // Prefer --answers file, then --from-json as PlanAnswers, else flags / full PlanWriteInput JSON.
    if let Some(path) = answers {
        let a = load_plan_answers(&path)?;
        return Ok(PlanWriteInput {
            client: a.client,
            model: a.model,
            security: a.security,
            performance: a.performance,
            error_handling: a.error_handling,
            reviewers: a.reviewers,
            evangelists: a.evangelists,
            spawn_mode: a.spawn_mode,
            eval_path: eval,
            map_path: map,
            pack_path: pack,
            scan_path: scan,
        });
    }

    if let Some(raw) = from_json {
        let v: serde_json::Value =
            serde_json::from_str(&raw).context("parse --from-json for plan-write")?;
        // PlanAnswers from plan-confirm (no eval_path) vs full PlanWriteInput JSON
        if v.get("eval_path").is_none() {
            let a: scrutiny_core::PlanAnswers =
                serde_json::from_value(v).context("parse plan-answers --from-json")?;
            return Ok(PlanWriteInput {
                client: a.client,
                model: a.model,
                security: a.security,
                performance: a.performance,
                error_handling: a.error_handling,
                reviewers: a.reviewers,
                evangelists: a.evangelists,
                spawn_mode: a.spawn_mode,
                eval_path: eval,
                map_path: map,
                pack_path: pack,
                scan_path: scan,
            });
        }
        let mut input: PlanWriteInput =
            serde_json::from_value(v).context("parse PlanWriteInput --from-json")?;
        if input.eval_path.as_os_str().is_empty() {
            input.eval_path = eval;
        }
        if input.map_path.is_none() {
            input.map_path = map;
        }
        if input.pack_path.is_none() {
            input.pack_path = pack;
        }
        if input.scan_path.is_none() {
            input.scan_path = scan;
        }
        return Ok(input);
    }

    Ok(PlanWriteInput {
        client: client.context("plan-write requires --client (or --answers / --from-json)")?,
        model: model.context("plan-write requires --model (or --answers / --from-json)")?,
        security: security
            .context("plan-write requires --security (or --answers / --from-json)")?,
        performance: performance
            .context("plan-write requires --performance (or --answers / --from-json)")?,
        error_handling: error_handling
            .context("plan-write requires --error-handling (or --answers / --from-json)")?,
        reviewers: reviewers.unwrap_or(0),
        evangelists: evangelists.unwrap_or(0),
        spawn_mode: "team".into(),
        eval_path: eval,
        map_path: map,
        pack_path: pack,
        scan_path: scan,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parley_stack_honors_client_flag_after_stack() {
        let cli = Cli::try_parse_from(["scrutiny", "parley", "stack", "--client", "cursor"])
            .expect("parse");
        match cli.cmd {
            Commands::Parley { client, rest, .. } => {
                assert_eq!(client.as_deref(), Some("cursor"));
                assert_eq!(rest, vec!["stack"]);
            }
            other => panic!("expected Parley, got {other:?}"),
        }
    }

    #[test]
    fn parley_client_flag_before_stack() {
        let cli = Cli::try_parse_from(["scrutiny", "parley", "--client", "cursor", "stack", "2"])
            .expect("parse");
        match cli.cmd {
            Commands::Parley { client, rest, .. } => {
                assert_eq!(client.as_deref(), Some("cursor"));
                assert_eq!(rest, vec!["stack", "2"]);
            }
            other => panic!("expected Parley, got {other:?}"),
        }
    }

    #[test]
    fn adjudicate_supports_global_yes_before_and_after_command() {
        let before =
            Cli::try_parse_from(["scrutiny", "-y", "adjudicate", "--pr", "42"]).expect("parse");
        assert!(before.yes);
        assert!(matches!(before.cmd, Commands::Adjudicate { .. }));

        let after =
            Cli::try_parse_from(["scrutiny", "adjudicate", "--pr", "42", "-y"]).expect("parse");
        assert!(after.yes);
    }

    #[test]
    fn ready_stack_parses_number() {
        let cli = Cli::try_parse_from(["scrutiny", "ready", "stack", "2"]).expect("parse");
        match cli.cmd {
            Commands::Ready {
                pr, rest, ticket, ..
            } => {
                assert!(pr.is_none());
                assert!(ticket.is_none());
                assert_eq!(rest, vec!["stack", "2"]);
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    #[test]
    fn ready_accepts_pr_and_ticket() {
        let cli = Cli::try_parse_from(["scrutiny", "ready", "--pr", "42", "--ticket", "NERO-1"])
            .expect("parse");
        match cli.cmd {
            Commands::Ready {
                pr, ticket, rest, ..
            } => {
                assert_eq!(pr.as_deref(), Some("42"));
                assert_eq!(ticket.as_deref(), Some("NERO-1"));
                assert!(rest.is_empty());
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    #[test]
    fn probe_stack_honors_client_flag_after_stack() {
        let cli = Cli::try_parse_from(["scrutiny", "probe", "stack", "--client", "claude"])
            .expect("parse");
        match cli.cmd {
            Commands::Probe { client, rest, .. } => {
                assert_eq!(client.as_deref(), Some("claude"));
                assert_eq!(rest, vec!["stack"]);
            }
            other => panic!("expected Probe, got {other:?}"),
        }
    }

    #[test]
    fn probe_post_flag_parses_before_and_after_stack() {
        for argv in [
            vec!["scrutiny", "probe", "--post"],
            vec!["scrutiny", "probe", "stack", "--post"],
        ] {
            let cli = Cli::try_parse_from(&argv).expect("parse");
            match cli.cmd {
                Commands::Probe { post, .. } => assert!(post, "{argv:?}"),
                other => panic!("expected Probe, got {other:?}"),
            }
        }
    }
}
