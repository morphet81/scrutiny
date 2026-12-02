# Scrutiny

CLI + agent skills that review PRs, implement tickets, and clear review comments — with as much work as possible in deterministic Rust, not in the model.

| Command | Does |
|---------|------|
| **`scrutiny probe`** | Review a local branch or GitHub PR |
| **`scrutiny forge`** | Implement a ticket (Jira / GitHub / GitLab / inline) |
| **`scrutiny parley`** | Fix unresolved PR review threads |
| **`scrutiny ready`** | Resolve threads, mark PR ready, nominate reviewers, Jira In Review (`stack`) |
| **`scrutiny bench`** | Token-usage compare: cli vs skill vs skill+caveman |

Skills `/scrutiny`, `/forge`, `/parley` wrap the same flows for IDE agents.

Scripts write small JSON under `.scrutiny/`. Agents decide and edit; they do not re-explore the repo for plumbing.

---

## Install

```bash
brew tap morphet81/homebrew-tools
brew install scrutiny
# or: brew install morphet81/homebrew-tools/scrutiny

scrutiny skills-install -g -y --skill '*'
```

Upgrade: `brew update && brew upgrade scrutiny`.

**Need only skills** (binary already on PATH):

```bash
scrutiny skills-install -g -y --skill '*'
# or: npx skills add morphet81/scrutiny -g -y --skill '*'
```

**Prerequisites:** `git`. Optional: `gh` (PR + GitHub issues), `acli` (Jira), `glab` (GitLab), `fcli` (Figma). For probe/parley/forge agents: `claude`, `agent`/`cursor-agent`, and/or `codex` on PATH. `npx` for `skills-install`.

First run copies [`config/default.toml`](config/default.toml) → `~/.scrutiny/config.toml`. Add `.scrutiny/` to the repo `.gitignore` (CLI warns if missing).

---

## Quick start

### Probe — review

```bash
scrutiny probe                    # open PR for current branch (gh pr view), else local diff
scrutiny probe --pr 42
scrutiny probe --client claude --spawn-mode isolated
scrutiny probe --post             # auto-post every finding, no per-finding confirmation
```

Without `--pr`, scrutiny runs `gh pr view` in the working directory to find the open PR for the current branch. When found, it diffs the PR base…head and writes artifacts under `.scrutiny/<pr>/`. With no open PR, it falls back to a local branch diff vs the detected base.

Flow: detect agent CLI → eval / map / pack / scan → plan knobs → agents (+ parallel PR summary) → triage → post comments to the PR.

Artifacts: `<repo>/.scrutiny/<pr>/` (or `.scrutiny/local/`). Config: `~/.scrutiny/config.toml`.

Resume triage/post from an existing AI report (skip analyze/agents):

```bash
scrutiny probe --from-report .scrutiny/42/report.json [--pr 42] [--scan .scrutiny/42/scan.json]
```

**Stack** (probe every open PR in the current `gh stack`):

```bash
scrutiny probe stack
scrutiny probe stack 2
scrutiny probe stack --client claude -y
```

- Optional stack number runs `gh stack checkout N` first (then restores your branch)
- Plan knobs asked once on the first PR, reused for the rest
- Reviews all open PRs first; triage runs one PR at a time after
- Requires `gh stack` (same flags as single-PR probe: `--client`, `--spawn-mode`, `--post`, `-y`/`--yes`, …)

**`--post`**: triage takes the suggested decision for every finding (first fix option, else Post) and submits the review — no per-finding prompts. Works with single PR and `probe stack` (posts to each PR). Missing PR link → skip with a message; pass `--pr` to target one.

Global **`-y` / `--yes`**: every command that prompts takes the suggested/default answer (plan knobs, forge TDD confirm, stack push, triage, etc.).

### Forge — implement

```bash
# Multi-ticket (default): assign → In Progress → worktree → tab → implement
scrutiny forge PROJ-123
scrutiny forge https://…/browse/PROJ-1 https://…/browse/PROJ-2

# Current folder only (prompts unless -y / --from-json)
scrutiny forge --here PROJ-123
scrutiny forge --here --inline --input "Add dark mode toggle"
```

**Default `forge <jira…>`** (see `[forge.all]` / `[forge_all]` in config):

1. Assign (`jira_assignee`, default `@me`)
2. Transition to `in_progress_status` (default `In Progress`)
3. Create branch `{branch_prefix}-…` + worktree under `worktree_parent_folder`
4. Copy `[forge.all].copy_files` from forge cwd into the worktree (if any)
5. Run `[forge.all].init_commands` in the worktree (if any)
6. Open a tmux/zellij/Herdr tab in that worktree (one ticket at a time; stop before EMFILE on zellij)
7. Run `scrutiny forge --here --yes` with knobs from `[forge.all]` (`use_tdd`, `test_coverage`, `require_e2e`, `team_size`, `spawn_mode`, `agent_cli`, `model`) in that tab, then exit the multi-ticket host

**`--here`:** fetch ticket → optional Figma → knobs (TDD, coverage, e2e, spawn) → optional TDD plan confirm → implement in the current folder. **Temporary default:** skip verify gate (tests) and ship (commit / draft PR); run `scrutiny pr` afterwards. Set `forge.skip_verify` / `forge.skip_ship` to `false` to restore the full pipeline.

### Cleanup — tear down forge task tab (or agent panes)

**Agent panes** (free zellij/tmux/Herdr panes without killing the session). On zellij, check the server FD count first so you know whether panes are the cost:

```bash
lsof -p <zellij-server-pid> | wc -l   # header is included
scrutiny cleanup --agents             # confirm first
scrutiny cleanup --agents -y          # no prompt
lsof -p <zellij-server-pid> | wc -l
```

Closes leftover `claude` / cursor `agent` / `scrutiny probe|parley` panes across the session. Keeps interactive shells. Does not remove worktrees or close tabs. Probe/parley also auto-close held/exited agent panes in the origin tab on exit.

**Forge task tab** (from inside a multi-ticket forge worktree / tab):

```bash
scrutiny cleanup      # confirm first
scrutiny cleanup -y   # no prompt
```

1. Close other panes in the current tmux window / zellij / Herdr tab  
2. `git worktree remove --force` this folder (if it is a linked worktree)  
3. Delete the task branch  
4. Close the tab / session (uses `item-surface.json` when present)

Steps that do not apply are skipped.

### Info — colorful ticket card

```bash
scrutiny info NERO-730
scrutiny info https://…/browse/NERO-730
scrutiny info   # detect KEY-123 from current branch
```

Prints summary, description, custom text fields (Expected / Actual / Steps, …), ticket URL/status, and related GitHub PRs (`gh`) when found.

### Adjudicate PR comments

```bash
scrutiny adjudicate
scrutiny adjudicate --pr 42
scrutiny adjudicate --pr 42 -y
```

Fetches unresolved threads, asks agent for insight and accept/refuse reply drafts, then lets you accept suggested reply, refuse comment with rationale, or write custom reply. `-y` posts each agent-recommended response. This command only replies; it does not edit code, resolve threads, commit, or push.

### Parley — clear review comments

```bash
scrutiny parley
scrutiny parley --pr 42
```

Flow: fetch unresolved threads → fix agents → verifier → optional evangelist → pre-push gate → commit + push → reply under each thread.

**Stack** (parley every open PR in the current `gh stack`, bottom→top):

```bash
scrutiny parley stack
scrutiny parley stack 2
```

- Visualizes with `gh stack view --short`
- Each layer: rebase onto parent → `gh pr view` + unresolved-thread check → skip parley if none → else autonomous parley (commit + reply, **no** push) → `gh stack rebase`
- On rebase conflict (`git rebase` or `gh stack rebase`): spawn a conflict-resolve agent, stage, then `--continue` (up to 5 rounds). Use `--client` / `default_client` for that agent.
- Stops on first non-conflict failure (or unresolved conflict) with the branch/PR and reason
- Asks before `gh stack push` at the end
- Optional stack number runs `gh stack checkout N` first (then restores your branch)
- Requires `gh stack`

Set `headless = false` to open each agent in a visible terminal (claude/cursor; tmux/zellij/Herdr/macOS). Agent panes start from a terminal-server env (non-login shell), so the agent is re-exec'd through your login shell (`$SHELL -lic`) to pick up profile PATH/auth env — otherwise Claude reports "Not logged in".
Detection: `$HC_TERMINAL_ID` → Herdr (before tmux/zellij), then `$TMUX` / `$ZELLIJ`, then iTerm2 / Terminal.app. **Herdr** (via `herdr-app`): forge opens a **new tab** in the current space per ticket; probe/parley **stack panes vertically** (max 4 per column, then a new column to the right) pinned to the **origin tab** where scrutiny started (temporarily selects that tab for each split, then restores your view). Zellij panes pin to the **origin tab** where scrutiny started (not the tab you happen to be viewing). Prefer zellij ≥0.44 (`--near-current-pane` / `--tab-id`) to avoid focus steal; older zellij uses a goto-tab fallback. Multi-ticket `forge` starts tickets **one-by-one** in the current session, stops before the zellij **server** open-file limit (EMFILE — session wipe), lists started vs skipped keys, and **exits the host** after launching drivers (work continues in tabs). The same EMFILE preflight runs for non-headless **`probe`** and **`parley`** before opening agent panes (colorful refusal with the steps in [Zellij EMFILE](#zellij-emfile-macos)). Herdr skips that EMFILE preflight. Preflight compares server FD count to the **server** soft limit. A `ulimit` in a pane does not change that server. On exit, probe/parley force-close tracked panes and sweep held/exited agent panes in the origin tab. Pane cleanup verifies process identity before SIGKILL (avoids killing the zellij client on PID reuse). Tmux splits into the origin window (`$TMUX_PANE`).

### Zellij EMFILE (macOS)

Zellij 0.45 panics on `EMFILE` and wipes the session. On macOS the server takes launchd's soft `maxfiles` at start (often 256). A shell whose own `ulimit -n` is already high does not raise a server that is already running, and a server reparented to pid 1 keeps the launchd soft limit it was born with. Global headroom (`kern.maxfiles`, `kern.maxfilesperproc`) can be large while that server is still capped at 256.

One idle pane held 2 extra FDs (a PTY pair) and released them on close. A per-pane leak is unproven. Closing panes and raising the launchd limit are separate paths. Use the count to choose.

From a normal terminal, outside the session:

```bash
launchctl limit maxfiles
ps aux | grep 'zellij --server'          # note the pid
lsof -p <pid> | wc -l                     # header is included
```

If leftover agent panes are the bulk of that count, close those panes and count again (`scrutiny cleanup --agents`). That does not exit zellij.

To let a **new** server open more than 256 FDs, raise the launchd soft limit, then start zellij again. The running server does not pick this up. Exit that session yourself from outside zellij. Do not run `kill-session` from inside a pane.

```bash
sudo launchctl limit maxfiles 61440 524288
launchctl limit maxfiles                  # 61440  524288
# exit the old session from outside, then:
zellij
```

In a pane of the new server, `ulimit -n` should be 61440, not 256. `lsof -p <new-server-pid> | wc -l` can then exceed 256. If the hard ceiling is lower than 524288, `sysctl kern.maxfilesperproc` is the per-process cap.

This limit change is not permanent across reboot, and it is not the only way out.

Caveman-ultra style is **on by default** (`caveman = true`): every spawned prompt gets an embedded ultra preamble, and scrutiny instruction text uses caveman dialect. Set `caveman = false` or `SCRUTINY_NO_CAVEMAN=1` for plain English.

### Ready — send the PR for review

```bash
scrutiny ready
scrutiny ready --pr 42
scrutiny ready --ticket NERO-730
scrutiny ready stack
scrutiny ready stack 2
```

`stack` runs the same steps on every open PR in the current `gh stack`, bottom to top. `stack 2` runs `gh stack checkout 2` first, then restores your branch. Each PR takes its Jira key from its own branch name, then its title or body.

1. Mark every unresolved review thread resolved
2. `gh pr ready` (already-ready is a no-op)
3. Nominate reviewers from `[ready].reviewers` (`reviewer_count` of them, random when the pool is larger) and request review. Empty `reviewers` or `reviewer_count = 0` → skip this step
4. Transition the Jira ticket to `[ready].in_review_status` (default `In Review`). Empty status, or no `KEY-123` on `--ticket` / the branch / the PR title or body → skip

Reviewer entries are emails or GitHub logins. Emails resolve through the repo owner's verified org-domain emails, then GitHub user search. The PR author is left off the request.

### Bench — token compare

Compare **cli** (`scrutiny probe` / `scrutiny forge`) vs **skill** (same agents + skill markdown preamble, no caveman) vs **skill-caveman** (preamble + caveman). Claude Code only — real `usage` from `--output-format json`.

```bash
scrutiny bench --workload both
scrutiny bench --workload probe --arms cli,skill-caveman --model sonnet
scrutiny bench --workload forge --fixtures true \
  --forge-from-json "$(cat bench/fixtures/forge-knobs.json)"
```

Default `--fixtures true` builds a disposable mini repo per arm under `.scrutiny/bench/<id>/`. Report: `bench-report.json` + table on stderr; path on stdout.

Env knobs used internally: `SCRUTINY_NO_CAVEMAN`, `SCRUTINY_BENCH_SKILL_PREAMBLE` (do not set by hand unless debugging).

---

## Config

Partial files are fine — every key has a default. Set only overrides.

| File | Role |
|------|------|
| `~/.scrutiny/config.toml` | Global (created from shipped defaults) |
| `<repo>/scrutiny.toml` | Per-project override (walks up from `--cwd`, else the process cwd) |

Merge is deep per key: the project file wins on every key it sets; tables merge key-by-key; scalars and arrays replace wholesale. Keys the project file leaves out stay on the global config. The nearest `scrutiny.toml` wins; the walk stops at the git root.

```toml
# scrutiny.toml — override only what this repo needs
default_client = "codex"

[models.claude]
m = "sonnet"

[git]
base_candidates = ["develop", "main"]
```

### Top-level

| Key | Default | Explanation |
|-----|---------|-------------|
| `default_client` | `"claude"` | AI client: `claude` \| `cursor` \| `codex` |
| `headless` | `true` | `true` = capture agent stdout. `false` = visible terminal window (claude/cursor; tmux/zellij/Herdr/Terminal/iTerm2). Codex stays headless. Applies to probe, forge, parley |
| `caveman` | `true` | Inject caveman-ultra preamble + dialect into spawned-agent prompts. `false` or `SCRUTINY_NO_CAVEMAN=1` = plain English |
| `force_client` | unset | Skip client prompt for `scrutiny probe` |
| `force_spawn_mode` | unset | Skip spawn prompt: `isolated` \| `team`. Unset → prompt (default **isolated**) |
| `editor` | unset | PR description editor; else `$VISUAL` → `$EDITOR` → `vi`. May include args (`"code --wait"`) |

### `[models.<client>]`

Model id per complexity tier for `claude` / `cursor` / `codex`.

| Key | Default (claude) | Default (cursor) | Default (codex) |
|-----|------------------|------------------|-----------------|
| `xs` | `haiku` | `composer-2-fast` | `gpt-5.3-codex` |
| `s` | `haiku` | `composer-2-fast` | `gpt-5.3-codex` |
| `m` | `sonnet` | `claude-4.6-sonnet-medium-thinking` | `gpt-5.5-medium` |
| `l` | `opus` | `claude-sonnet-5-thinking-high` | `gpt-5.6-sol-medium` |
| `xl` | `opus` | `claude-opus-4-8-thinking-high` | `gpt-5.6-terra-medium` |

Claude: Anthropic aliases or pinned ids — not Cursor slugs.

### `[probe]`

| Key | Default | Explanation |
|-----|---------|-------------|
| `pr_summary` | `true` | Parallel headless agent writes PR overview (purpose, architecture, good points, anchored concerns, review limits) shown before findings triage; anchored concerns are promoted into findings. Set `false` to skip |

### `[probe.review]`

Per-tier specialist toggles (`XS`…`XL` bools).

| Key | Default | Explanation |
|-----|---------|-------------|
| `security_by_tier` | XS/S off; M/L/XL on | Spawn security specialist when true for the eval tier |
| `performance_by_tier` | XS/S/M off; L/XL on | Spawn performance specialist |
| `error_handling_by_tier` | XS off; S–XL on | Spawn error-handling specialist |

### `[probe.review.signals]`

Content-signal gating (path globs + diff regexes). Full lists live in [`config/default.toml`](config/default.toml).

| Key | Default | Explanation |
|-----|---------|-------------|
| `ignore_content_signals` | `false` | If `true`, tier toggles alone decide specialists (ignore path/diff hits) |
| `security_path_globs` | auth/api/secrets… | Paths that activate security review |
| `security_diff_patterns` | fetch/JWT/eval… | Diff regexes that activate security review |
| `performance_path_globs` | hooks/domain/stores… | Paths that activate performance review |
| `performance_diff_patterns` | useEffect/map/Mutex… | Diff regexes for performance |
| `performance_css_path_globs` | `**/*.{css,scss,sass,less}` | CSS paths for perf CSS checks |
| `performance_css_patterns` | nth-child/keyframes… | CSS diff regexes |
| `error_handling_diff_patterns` | try/catch/Result/unwrap… | Diff regexes for error-handling |

### `[probe.agents]`

| Key | Default | Explanation |
|-----|---------|-------------|
| `max_agents_total` | `4` | Hard cap on concurrent review agents |
| `max_reviewers` | `2` | Cap on reviewers (also tightened when pack is small) |
| `max_evangelists` | `1` | Cap on evangelists (also caps parley verifiers) |

#### `[probe.agents.reviewers_by_tier]`

Suggested reviewer count per eval tier (then capped by `max_reviewers` / `max_agents_total`).

| Key | Default |
|-----|---------|
| `XS` | `0` |
| `S` | `1` |
| `M` | `1` |
| `L` | `2` |
| `XL` | `2` |

#### `[probe.agents.evangelists_by_tier]`

Suggested evangelist count per eval tier (then capped by `max_evangelists` / `max_agents_total`).

| Key | Default |
|-----|---------|
| `XS` | `0` |
| `S` | `0` |
| `M` | `0` |
| `L` | `1` |
| `XL` | `1` |

### `[git]`

| Key | Default | Explanation |
|-----|---------|-------------|
| `base_candidates` | `["main","master","develop"]` | Branch names tried when resolving the review/forge base |
| `exclude_globs` | lockfiles, `node_modules`, `dist`, snaps… | Paths excluded from eval/pack |
| `artifact_globs` | `coverage/*`, playwright reports… | Never staged by forge/parley commits — cleaned from the tree instead |

### `[probe.pack]`

Review-pack size and cross-file budgets.

| Key | Default | Explanation |
|-----|---------|-------------|
| `max_chars` | `48000` | Total pack character budget |
| `doc_digest_lines` | `40` | Max lines kept from doc files |
| `symbol_context_lines` | `3` | Kept so old configs still parse. Slices are added lines only |
| `min_file_chars` | `1200` | Per-file floor before extra symbol bodies |
| `source_weight` | `4` | Budget weight for source files |
| `test_weight` | `2` | Budget weight for tests |
| `doc_weight` | `1` | Budget weight for docs |
| `enable_xref` | `true` | Resolve cross-file referenced signatures |
| `xref_max_symbols` | `40` | Max symbols resolved via xref |
| `xref_max_files_scanned` | `300` | Max files scanned for xref |
| `xref_char_budget` | `6000` | Char budget for xref snippets |
| `xref_body_lines` | `40` | Max body lines per xref hit |
| `annex_char_budget` | `12000` | Extra annex budget |

### `[pack.explore]`

Bounded agent exploration beyond the pack.

| Key | Default | Explanation |
|-----|---------|-------------|
| `enable` | `true` | Allow extra reads outside the pack |
| `max_extra_reads` | `6` | Cap on extra file reads |
| `max_extra_chars` | `24000` | Cap on chars from extra reads |
| `prefer_read_over_bash` | `true` | Prefer Read tool over shell |
| `allow_repo_grep` | `false` | Allow whole-repo grep |
| `require_pack_path_hint` | `true` | Extra reads must relate to a pack path |

### `[scan]` / `[scan.i18n]`

| Key | Default | Explanation |
|-----|---------|-------------|
| `scan.enable` | `true` | Run deterministic scan before AI review |
| `scan.commands` | `[]` | Extra lint commands (repo cwd) |
| `scan.i18n.enable` | `true` | Check locale JSON catalogs |
| `scan.i18n.reference_locale` | `"en"` | Locale other files must cover |
| `scan.i18n.path_globs` | `**/locales/*.json` etc. | Where locale files live |
| `scan.i18n.check_placeholders` | `true` | Flag mismatched `{placeholders}` |
| `scan.i18n.check_empty_values` | `true` | Flag empty translation values |
| `scan.i18n.full_catalog` | `false` | Compare full catalogs vs change-scoped |
| `scan.i18n.plural_aware_filtering` | `true` | Ignore missing keys for unsupported plural categories (e.g., `_one` in `ms`/`th`). Unknown locales remain conservative. |
| `scan.i18n.locale_plural_categories` | `{}` | Override map: locale → categories `["zero","one","two","few","many","other"]`. Built-in covers common single-category locales. |

### `[forge]`

| Key | Default | Explanation |
|-----|---------|-------------|
| `approach` | unset | Force `tdd` \| `heads_down` \| `plan`; omit → prompt |
| `e2e` | unset | Force e2e on/off; omit → prompt |
| `agents` / `testers` / `reviewers` / `evangelists` | unset | Force team counts; omit → prompt |
| `model` | unset | Pin model id; omit → complexity suggestion + prompt |
| `enable_figma` | `true` | Export Figma when ticket has links (`fcli`) |
| `enable_lore` | `true` | Include project lore in context |
| `enable_ticket_writeback` | `true` | Allow writing back to the ticket |
| `enable_po` | `true` | Enable PO/team planning roles |
| `enable_branch` | `true` | Interactive branch / worktree step |
| `default_approach` | `"tdd"` | Default when prompting |
| `default_agents` | `2` | Default developer agents |
| `default_testers` | `1` | Default testers |
| `default_reviewers` | `1` | Default reviewers |
| `default_evangelists` | `0` | Default evangelists |
| `verify_commands` | `[]` | Explicit verify-gate commands; empty → auto-detect harness |
| `verify_max_loops` | `2` (shipped) | Max fix loops before gate fails (`5` if key omitted from a minimal file) |
| `verify_coverage` | `true` | Gate on coverage % when measurable |
| `skip_verify` | `true` (temporary) | Skip host verify gate after implement; set `false` to restore |
| `skip_ship` | `true` (temporary) | Skip commit + draft PR; use `scrutiny pr` after; set `false` to restore |
| `prepush_cmd` | unset | Override pre-push checks in the verify gate; empty → `git hook run pre-push` if a hook exists |
| `branch_headless` | `"auto"` | `"auto"` follow detection \| `"never"` stay on current branch |
| `pr_description_prompt` | unset | If set, dedicated agent writes PR body from this prompt + diff |

### `[forge_all]` / `[forge.all]`

Used by multi-ticket `scrutiny forge <jira…>`.

| Key | Default | Meaning |
|-----|---------|---------|
| `branch_prefix` | `feat` | Prefix for new branches (`feat-nero-123`) |
| `worktree_parent_folder` | `..` | Where worktrees are created (absolute or relative to repo root) |
| `use_tdd` | `true` | Default TDD knob |
| `test_coverage` | `100` | Default coverage % |
| `require_e2e` | `true` | Default e2e knob |
| `team_size` | `2` | Implement agent count |
| `spawn_mode` | `single` | `single` \| `team` |
| `agent_cli` | `claude` | `claude` \| `cursor` \| `codex` |
| `model` | `sonnet` | Model id / tier |
| `jira_assignee` | `@me` | `acli jira workitem assign` target |
| `in_progress_status` | `In Progress` | Transition status name |
| `copy_files` | `[]` | Relative paths from forge cwd copied into each worktree before init (files or dirs) |
| `init_commands` | `[]` | Shell commands run in each worktree before forge (`sh -c`, cwd = worktree) |

### `[forge.complexity]`

Ticket scoring → tier → `[models.<client>]`. Lists default in `config/default.toml`.

| Key | Default | Explanation |
|-----|---------|-------------|
| `story_point_fields` | `story_points`, Jira customfields… | Fields tried for story points |
| `breadth_keywords` | refactor, migrate… | +8 pts/hit (cap 2) |
| `integration_keywords` | api, webhook… | +6 pts/hit (cap 2) |
| `risk_keywords` | auth, payment… | +10 pts/hit (cap 2) |
| `trivial_keywords` | typo, minor… | −8 pts/hit (cap 2) |
| `bump_labels` | urgent, epic… | +6 pts (max 1) |
| `lower_labels` | trivial, small… | −6 pts (max 1) |
| `tier_thresholds` | `[18,35,55,95]` | Inclusive upper bounds for XS/S/M/L; above → XL |

Also scored (not configurable lists): AC count, description size, issue type, Figma URLs, comment volume.

### `[ready]`

Used by `scrutiny ready`.

| Key | Default | Explanation |
|-----|---------|-------------|
| `reviewers` | `[]` | Emails or GitHub logins eligible for nomination. Empty → do not request reviews |
| `reviewer_count` | `1` | How many of `reviewers` to pick at random. `0` → do not request. Count ≥ pool size nominates everyone |
| `in_review_status` | `"In Review"` | Jira status for `acli jira workitem transition`. Empty → skip |

### `[parley]`

| Key | Default | Explanation |
|-----|---------|-------------|
| `default_members` | `1` | Default fix agents (capped by comment count) |
| `default_verifiers` | `1` | Agents that check fixes actually address threads |
| `default_evangelists` | `1` | Optional architecture/quality pass (isolated) |
| `repair` | `true` | Re-implement stubs / verifier rejects before replies |
| `prepush_cmd` | unset | Override quiet pre-push gate command; else repo hook |
| `prepush_fix_max_loops` | `5` | Max check → plan+fix → re-check cycles in the gate |
| `prepush_fix_max_chunks` | `8` | Cap on fix chunks the plan agent may emit |
| `push_fix_max_loops` | `2` | **Deprecated** — use `prepush_fix_max_loops` |
| `agent_wall_secs` | unset | **Deprecated** — use `[timeouts].parley_agent_wall_secs` |
| `prepush_fix_wall_secs` | unset | **Deprecated** — use `[timeouts].parley_prepush_fix_wall_secs` |

### `[agent_models]`

Per-role model override. Key = agent label with `-` → `_` (same as `[prompts.agents]`). Value = tier `xs` \| `s` \| `m` \| `l` \| `xl` (resolved via `[models.<client>]`) **or** a raw model id. Unset → session model.

Prefer per-command maps (`[probe.agent_models]`, `[forge.agent_models]`, `[parley.agent_models]`); they merge into this flat table. Prefix catch-all: `parley = "l"` covers every `parley_*` role; probe `default = "m"` (flat key `probe`) covers bare probe roles (`reviewer`, `consolidator`, `error_handling`, …). Exact role still wins. Special defaults when neither family nor role is set: `parley_prepush_plan` → client `xs`; `forge_loc_estimate` → `m`.

Always-headless agents (run headless even when `headless = false`) honor the same overrides: probe `consolidator`, probe `ask`, forge `pr_description`.

```toml
[probe.agent_models]
consolidator = "m"
ask = "m"
# default = "m"

[forge.agent_models]
# pr_description = "m"

[agent_models]
parley = "l"
# parley_prepush_plan = "xs"
# parley_push_fix = "m"
```

### `[timeouts]`

Seconds. `agent_wall_secs` is the base; unset stages derive from it (`0` = unset). A timeout kills the agent; stage reports `TIMEOUT`.

| Key | Default | Explanation |
|-----|---------|-------------|
| `agent_wall_secs` | `600` | Base for every stage below |
| `progress_secs` | `15` | “Still running” tick interval |
| `nonheadless_wall_secs` | base ×3 (`1800`) | Agents in a visible terminal |
| `probe_isolated_wall_secs` | base | Isolated probe agents |
| `probe_team_wall_secs` | base | Team-mode probe lead |
| `probe_consolidate_wall_secs` | base | Isolated consolidate pass |
| `probe_summary_wall_secs` | base | PR overview agent (parallel; before triage) |
| `probe_ask_wall_secs` | base | Triage “Ask a question…” |
| `forge_test_plan_wall_secs` | base | TDD test-plan agent |
| `forge_pr_description_wall_secs` | base | PR description agent |
| `forge_implement_wall_secs` | base ×2 (`1200`) | Implement agent |
| `forge_fix_wall_secs` | base ×2 (`1200`) | Verify-gate fix agent |
| `forge_bulk_item_wall_secs` | base ×8 (`4800`) | One multi-ticket forge item |
| `parley_agent_wall_secs` | base | Member / verifier / evangelist |
| `parley_prepush_plan_wall_secs` | `120` | Pre-push plan agent (split log → chunks) |
| `parley_prepush_fix_wall_secs` | base ×2 (`1200`) | Pre-push fix agent (per chunk) |
| `headless_first_output_secs` | `90` | Kill headless agent with no stdout yet (`0` = disable) |

```toml
[timeouts]
forge_implement_wall_secs = 3600
```

### `[prompts]`

Inject text into spawned-agent prompts without rebuilding. Order: **`global` → `<role>` → scrutiny’s prompt**.

| Key | Default | Explanation |
|-----|---------|-------------|
| `global` | `""` | Prepended to every spawned agent |
| `agents.<role>` | unset | Prepended for one role only |

Role key = agent label with `-` → `_`. Unknown keys ignored. Team mode: only the lead’s prompt is injected — not sub-agents the lead spawns.

| Surface | Role keys |
|---------|-----------|
| probe | `reviewer`, `evangelist`, `security`, `performance`, `error_handling`, `lead` |
| parley | `parley_member`, `parley_lead`, `parley_verifier`, `parley_evangelist`, `parley_repair`, `parley_prepush_plan`, `parley_push_fix` |
| forge | `forge_test_plan`, `forge_test_plan_revise`, `forge_implement`, `forge_po_team`, `forge_verify_fix` |

```toml
[prompts]
global = "Cite file:line. Never edit generated code."

[prompts.agents]
reviewer = "Prioritise null-safety and async races."
forge_implement = "Match existing Result/anyhow style."
```

---

## Details

### Spawn modes (probe / parley)

| Mode | Behavior |
|------|----------|
| **isolated** (default) | Script runs reviewers/evangelists/specialists in parallel; script collates + dedupes. Lower token cost |
| **team** | One lead agent embeds role briefs, spawns members, returns one findings JSON. Higher token cost |

```bash
scrutiny agent-prompt --role reviewer --pack .scrutiny/42/pack.json
scrutiny agent-prompt --role lead --pack .scrutiny/42/pack.json --plan .scrutiny/42/plan.json
```

### Probe step pipeline

For IDE chaining / debugging (one-shot `probe` already runs this):

```bash
scrutiny eval [--base main --head <sha> --pr 42]
scrutiny map --eval .scrutiny/42/eval.json
scrutiny pack --map .scrutiny/42/map.json
scrutiny scan --map … --pack … --eval …
scrutiny plan-confirm --eval …
scrutiny plan-write --eval … --map … --pack … --scan … --answers …
scrutiny findings-init … && scrutiny findings-triage … && scrutiny post-comments …
```

`eval` scores XS…XL from diff size/scatter/risk. Docs are listed but not scored. Comment-only LOC is stripped.

`plan-confirm` asks model, security, performance, error-handling, reviewers, evangelists, spawn_mode. `plan-write` applies caps (small pack → ≤1 reviewer; evangelists only with architecture risk / tier L+; `skip_ai` for XS+docs).

### Findings & post-comments

Triage (TTY): ↑/↓ — Post / Ignore / Ask… (or fix option A/B…). Ask is its own menu item; Q&A stored on `ask_log`. Non-TTY: `P` / `I` / option letter / `ask <q>`.

Severities: `critical` \| `warning` \| `suggestion`. Bodies end with `[AI Agent]`.

| Placement | When |
|-----------|------|
| Line | Path + line on PR/pack diff |
| File | Path but line not commentable |
| Global | No path → `### Global notes` in review body |

Pending review on the PR → choose append-then-submit or close-and-recreate. Transient GitHub failures retry (4×, backoff). Resume failed posts with the same `post-comments` command — already-posted comments are skipped.

### Forge / parley discrete commands

```bash
scrutiny forge-fetch --input "…"
scrutiny forge-plan-write --ticket … --client … --model … --approach tdd …
scrutiny forge-context --ticket …
scrutiny forge-brief --ticket … --session … --context …

scrutiny parley-fetch …
scrutiny parley-plan-write …
scrutiny parley-reply                 # current-branch PR → .scrutiny/<pr>/parley-fixes.json
scrutiny parley-reply --fixes path.json
```

Each prints one JSON path on stdout.

### Pre-push gate

Forge verify and parley both run the repo’s pre-push checks quietly (log file, not a pane flood). Override with `forge.prepush_cmd` / `parley.prepush_cmd`. No hook and no override → gate is a no-op green.

Parley on failure: cheap plan agent (`[agent_models].parley_prepush_plan`, default `xs`) splits the log into chunks → one fix agent per chunk (parallel when file sets disjoint) → host commit → re-check.

### Claude auth

Log in once (`claude` → `/login`). Probe does not pass `--bare` unless `ANTHROPIC_API_KEY` is set or `SCRUTINY_CLAUDE_BARE=1`. Force OAuth with a key present: `SCRUTINY_CLAUDE_NO_BARE=1`.

### Token-saving habits

- Prefer **isolated** spawn  
- Force knobs in config to skip prompts  
- Turn off Figma/lore when unused; set reviewers/evangelists to `0` for static-only  
- Tune `[review.signals]`, `[pack.explore]`, `[agents].max_agents_total`  
- Locale files are not AI-reviewed — `scan.i18n` covers them  

### Build (developers)

```bash
cargo build --release
./target/release/scrutiny probe --help
bash scripts/ensure-bin.sh
```

Binary fetch (non-brew): GitHub Release **latest** by default. Pin with `SCRUTINY_VERSION=…`. Force local build: `SCRUTINY_USE_LOCAL=1`. Override repo: `SCRUTINY_GITHUB_REPO` (default `morphet81/scrutiny`).

### Releases

Not on crates.io (`publish = false`). Tag with:

```bash
cargo release patch --execute
```

Tag `v*` builds platform binaries. Targets: `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`. Intel Mac builds via cargo in `ensure-bin`.

### Layout

```
skills/scrutiny/SKILL.md
skills/forge/SKILL.md
skills/parley/SKILL.md
config/default.toml
crates/scrutiny-cli/
crates/scrutiny-core/
scripts/ensure-bin.sh
```
