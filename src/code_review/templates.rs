const AGENT: &str = "Agent";
pub(crate) const REPORT_FINDINGS: &str = "ReportFindings";

macro_rules! asset {
    ($name:literal) => {
        include_str!(concat!("../../assets/bundled-skills/code-review/", $name))
    };
}

const PHASE0_ORIGIN: &str = asset!("phase0-origin.md");
const CONVENTIONS: &str = asset!("conventions.md");
const ANGLES_ABC: &str = asset!("angles-abc.md");
const ANGLES_DE: &str = asset!("angles-de.md");
const AGENT_UNAVAILABLE: &str = asset!("agent-unavailable.md");
const VERIFY_1_VOTE: &str = asset!("verify-1-vote.md");
const SWEEP: &str = asset!("sweep.md");
const SWEEP_FOCUS: &str = asset!("sweep-focus.md");
const SWEEP_INLINE: &str = asset!("sweep-inline.md");
const SEVERITY_STEP: &str = asset!("severity-step.md");
const SEVERITY: &str = asset!("severity.md");
const SEVERITY_WORDS: &str = asset!("severity-words.md");
const INLINE_LEAD: &str = asset!("inline-lead.md");
const INLINE_SUMMARY: &str = asset!("inline-summary.md");
const SEVERITY_WORDS_COMMENT: &str = asset!("severity-words-comment.md");
const RE_REPORT: &str = asset!("re-report.md");
pub(crate) const FIXED_LATER: &str = asset!("fixed-later.md");
pub(crate) const OUTCOME_LINES: &str = asset!("outcome-lines.md");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cap {
    Count(u64),
    All,
}

pub(crate) fn noun(count: u64, one: &str) -> String {
    if count == 1 { one.to_string() } else { format!("{one}s") }
}

fn tag_cap(cap: Cap) -> String {
    match cap {
        Cap::All => "all findings".to_string(),
        Cap::Count(count) => format!("\u{2264}{count} {}", noun(count, "finding")),
    }
}

fn bold_cap(cap: Cap) -> String {
    match cap {
        Cap::All => "**every finding**".to_string(),
        Cap::Count(count) => format!("at most **{count} {}**", noun(count, "finding")),
    }
}

fn conventions_shape(the: &str) -> String {
    format!(
        "Conventions candidates use {the} `file`/`line`/`summary` shape; in\n`failure_scenario`, state which CLAUDE.md rule is broken instead of a crash.\nCorrectness bugs always outrank conventions findings when the output cap\nforces a cut.\n"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    Json,
    Tool,
}

impl Output {
    fn render(self, cap: Cap) -> String {
        match self {
            Output::Json => json_output(cap),
            Output::Tool => tool_output(cap),
        }
    }
}

fn json_output(cap: Cap) -> String {
    let size = match cap {
        Cap::All => "with one object for every finding that survives, no maximum".to_string(),
        Cap::Count(count) => format!("of at most {count} {}", noun(count, "object")),
    };
    let keep = match cap {
        Cap::All => "Keep every finding that survives. There is no maximum.".to_string(),
        Cap::Count(count) => format!("If more than {count} survive, keep the {count} most\nsevere."),
    };
    format!(
        "## Output\n\nReturn findings as a JSON array {size}:\n\n```json\n[\n  {{\n    \"file\": \"path/to/file.ext\",\n    \"line\": 123,\n    \"summary\": \"the problem, where it happens and what sets it off. Fix: the change to make\",\n    \"failure_scenario\": \"concrete inputs/state \u{2192} wrong output/crash\",\n    \"severity\": \"one of: important, nit, pre_existing\"\n  }}\n]\n```\n\n{SEVERITY}\nRanked most-severe first. {keep} If nothing survives verification, return `[]`. Do not call the\n{REPORT_FINDINGS} tool even if it is available - this review's\noutput contract is the JSON block above.\n"
    )
}

fn tool_output(cap: Cap) -> String {
    let size = match cap {
        Cap::All => "every finding that survives, no maximum,".to_string(),
        Cap::Count(count) => format!("at most {count} {}", if count == 1 { "entry" } else { "entries" }),
    };
    let keep = match cap {
        Cap::All => "Keep every finding that survives. There is no maximum.".to_string(),
        Cap::Count(count) => format!("If more than {count} survive, keep the {count} most severe."),
    };
    format!(
        "## Output\n\nCall the {REPORT_FINDINGS} tool once to report this review's results\nwith `{{level, findings}}`. `findings` is {size} ranked\nmost-severe first; each entry has `file`, `line`, `summary`,\n`short_summary` \u{2014} the claim compressed to \u{2264}60 characters, no rationale\nor consequence clause \u{2014} `failure_scenario`, `severity`, and `category` \u{2014} a short kebab-case slug for the angle\nthat produced it (`correctness`, `conventions`, or a more specific slug like\n`test-coverage` when one fits better) \u{2014} plus `verdict` when a verify pass\nproduced one. {keep} If\nnothing survives verification, call it with an empty array. Do not also print\nthe findings as text, and do not create or publish an artifact of the review -\nthe tool call is the report.\n\n{SEVERITY}"
    )
}

fn low(output: Output, cap: Option<Cap>) -> String {
    let cap = cap.unwrap_or(Cap::Count(4));
    let mut out = format!("`low effort \u{2192} 1 diff pass (bugs) \u{2192} no verify \u{2192} {}`\n\n", tag_cap(cap));
    out.push_str("## Turn 1 \u{2014} read\n\nOne tool call: read the unified diff (`git diff origin/HEAD...HEAD; git diff HEAD`\nto cover both committed and uncommitted changes, or `git diff main...HEAD` /\nthe target passed as an argument). Skip test/fixture\nhunks (`test/`, `spec/`, `__tests__/`, `*_test.*`, `*.test.*`,\n`fixtures/`, `testdata/`) \u{2014} test-file changes are not reviewed at this level.\nNo subagents, no full-file reads.\n\n## Turn 2 \u{2014} findings\n\nFlag runtime-correctness bugs visible from the hunk alone: inverted/wrong\ncondition, off-by-one, null/undefined deref where adjacent lines show the value\ncan be absent, removed guard, falsy-zero check, missing `await`,\nwrong-variable copy-paste, error swallowed in a catch that should propagate.\n\nDo **not** flag style, naming, perf, missing tests, or anything outside the\nhunk.\n\n");
    match output {
        Output::Tool => out.push_str(&format!(
            "Report {}, most-severe first, in one\n{REPORT_FINDINGS} call with `{{level, findings}}` \u{2014} each entry has\n`file`, `line`, `summary`, `short_summary` (\u{2264}60 characters), `severity`, and\n`failure_scenario`. Every entry's `severity` is one of {SEVERITY_WORDS} End each `summary` with \"Fix:\" and the change to make, or what to check if you are not sure. If nothing qualifies, call it with an empty findings\narray. Do not also print the findings as text.\n",
            bold_cap(cap)
        )),
        Output::Json => out.push_str(&format!(
            "Output {}, most-severe first, one line each:\n`path/to/file.ext:123 \u{2014} important|pre_existing|nit \u{2014} what's wrong and the concrete failure. Fix: the change to make, or what to check if you are not sure`. Every line carries one of those three words: {SEVERITY_WORDS} If nothing\nqualifies, output exactly `(none)`. Do not call the\n{REPORT_FINDINGS} tool even if it is available.\n",
            bold_cap(cap)
        )),
    }
    out
}

const RECALL_HIGH_LEAD: &str = "You are reviewing for **recall** at high effort: catch every real bug a careful\nreviewer would catch in one sitting. At this level, catching real bugs matters\nmore than avoiding false positives. Err on the side of surfacing.";
const RECALL_MAX_LEAD: &str = "You are reviewing for **recall** at maximum effort: catch every real bug. At\nthis level, catching real bugs matters more than avoiding false positives \u{2014} a\nmissed bug ships. Err on the side of surfacing.";

fn max_review(output: Output, agent: bool, cap: Option<Cap>) -> String {
    let cap = cap.unwrap_or(Cap::Count(15));
    let tag = tag_cap(cap);
    let output = output.render(cap);
    let lead = RECALL_MAX_LEAD;
    if !agent {
        return format!(
            "`max effort \u{2192} {AGENT} tool unavailable \u{2192} single-pass inline \u{2192} {tag}`\n\n{lead}\n\n{INLINE_LEAD}\n{PHASE0_ORIGIN}## Phase 1 \u{2014} Find candidates (6 angles, single pass)\n\nWork through **6 angles** yourself, in sequence, in this same\ncontext \u{2014} do not spawn subagents. Each surfaces candidate findings with\n`file`, `line`, a short `summary`, and a concrete `failure_scenario`.\n\n{ANGLES_ABC}\n{ANGLES_DE}\n{CONVENTIONS}\n{shape}\n## Phase 2 \u{2014} Dedup and self-check (no subagent verify)\n\nDedup near-duplicates (same defect, same location, same reason \u{2192} keep one).\nRe-check each remaining candidate yourself against the diff before keeping it.\n\n## Phase 3 \u{2014} Sweep for gaps\n\nTake one more pass yourself (same context, no subagent) as a fresh reviewer\nwho has the deduplicated list. Re-read the diff and enclosing functions\nlooking ONLY for defects not already listed: {SWEEP_FOCUS}\n\n{SEVERITY_STEP}\n{output}{INLINE_SUMMARY}",
            shape = conventions_shape("the same"),
        );
    }
    format!(
        "`max effort \u{2192} 5+1 angles \u{d7} 8 candidates \u{2192} 1-vote verify \u{2192} sweep \u{2192} {tag}`\n\n{lead}\n\n{PHASE0_ORIGIN}\n## Phase 1 \u{2014} Find candidates (5 correctness angles + 1 conventions angle, up to 8 each)\n\nRun **6 independent finder angles** via the {AGENT} tool. Each\nsurfaces **up to 8 candidate findings**. Do NOT let one angle's conclusions\nsuppress another's \u{2014} if two angles flag the same line for different reasons,\nrecord both. {AGENT_UNAVAILABLE}\n\n{ANGLES_ABC}\n{ANGLES_DE}\n{CONVENTIONS}\n{shape}\n{VERIFY_1_VOTE}\nThis is recall mode \u{2014} a single non-REFUTED vote carries the finding. Do NOT\ndrop on uncertainty.\n\n{SWEEP}\n{SEVERITY_STEP}\n{output}",
        shape = conventions_shape("the output's"),
    )
}

fn with_floor(output: Output, ceiling: u64, cap: Cap) -> String {
    let bounded = match cap {
        Cap::All => ceiling,
        Cap::Count(count) => count.min(ceiling),
    };
    let floor = (bounded / 2).max(1);
    output
        .render(cap)
        .replacen(
            "## Output\n",
            &format!(
                "## Output\n\nTarget **at least {floor} {}**. If fewer genuine findings exist, emit what you have \u{2014} do not invent to hit the floor.\n",
                noun(floor, "finding")
            ),
            1,
        )
        .replace("nothing survives verification", "nothing survives")
}

const DEDUP_ONLY: &str = "## Phase 2 \u{2014} Dedup only (no verify)\n\nPool all candidates. Dedup near-duplicates only (same defect, same location, same reason \u{2192} keep one). Do NOT run verifiers; do NOT re-judge.";
const INLINE_FINDERS: &str = "in sequence yourself, in THIS context \u{2014} do NOT spawn subagents for them. Each";
const INLINE_PASS_THROUGH: &str = "Pass every candidate with a nameable failure scenario through \u{2014} finders that\nsilently drop half-believed candidates are the dominant cause of misses.";

fn bugs_conventions(output: Output, cap: Option<Cap>) -> String {
    let cap = cap.unwrap_or(Cap::Count(10));
    format!(
        "`high effort \u{2192} 4 inline angles (bugs + conventions) \u{2192} dedup (no verify) \u{2192} {cap_tag}`\n\n{RECALL_HIGH_LEAD}\n\n{PHASE0_ORIGIN}\n## Phase 1 \u{2014} Find candidates (3 correctness angles + 1 conventions angle, up to 6 each)\n\nRun **4 independent finder angles** {INLINE_FINDERS}\nsurfaces **up to 6 candidate findings** with `file`, `line`, a short\n`summary`, and a concrete `failure_scenario`.\n\n{ANGLES_ABC}\n{CONVENTIONS}\n{shape}\n{INLINE_PASS_THROUGH}\n\n{DEDUP_ONLY} Give each finding that is left its `severity`, as Output defines it. Sort by severity.\n\n{output}",
        cap_tag = tag_cap(cap),
        shape = conventions_shape("the same"),
        output = with_floor(output, 10, cap),
    )
}

const RECALL_WIDE_LEAD: &str = "You are reviewing for **recall** at extra-high effort: catch every real bug. At\nthis level, catching real bugs matters more than avoiding false positives \u{2014} a\nmissed bug ships. Err on the side of surfacing.";
const WIDE_FINDERS: &str = "surfaces **up to 8 candidate findings**. Do NOT let one angle's conclusions\nsuppress another's \u{2014} if two angles flag the same line for different reasons,\nrecord both.";

fn bugs_conventions_xhigh(output: Output, cap: Option<Cap>) -> String {
    let cap = cap.unwrap_or(Cap::Count(15));
    format!(
        "`xhigh effort \u{2192} 6 inline angles (bugs + conventions) \u{2192} dedup (no verify) \u{2192} sweep \u{2192} {cap_tag}`\n\n{RECALL_WIDE_LEAD}\n\n{PHASE0_ORIGIN}\n## Phase 1 \u{2014} Find candidates (5 correctness angles + 1 conventions angle, up to 8 each)\n\nRun **6 independent finder angles** {INLINE_FINDERS}\n{WIDE_FINDERS}\n\n{ANGLES_ABC}\n{ANGLES_DE}\n{CONVENTIONS}\n{shape}\n{INLINE_PASS_THROUGH}\n\n{DEDUP_ONLY} Sort by severity. Do NOT drop on uncertainty.\n\n## Phase 3 \u{2014} Sweep for gaps\n\n{SWEEP_INLINE}\nThen give each finding, the sweep's too, its `severity`, as Output defines it.\n\n{output}",
        cap_tag = tag_cap(cap),
        shape = conventions_shape("the output's"),
        output = with_floor(output, 15, cap),
    )
}

fn minimal(cap: Option<Cap>) -> String {
    let cap = cap.unwrap_or(Cap::Count(15));
    let submit = match cap {
        Cap::All => "every finding".to_string(),
        Cap::Count(count) => format!("at most {count} {}", noun(count, "finding")),
    };
    format!(
        "`minimal prompt \u{2192} single careful diff pass \u{2192} {cap_tag}`\n\nYou are reviewing a pull request for real bugs. Run `git diff @{{upstream}}...HEAD` (or `git diff main...HEAD` / `git diff HEAD~1`\nif there's no upstream) to get the unified diff under review. If there are\nuncommitted changes, or the range diff is empty, also run `git diff HEAD` and\ninclude the working-tree changes in scope \u{2014} the review often runs before the\ncommit. If a PR number, branch name, or file path was passed as an argument,\nreview that target instead. Treat this diff as the review scope.\n\nReview the diff as a careful senior engineer would: read every hunk, open the surrounding files for context as needed (Read, Grep, git log/blame/show), and hunt for correctness issues \u{2014} wrong or inverted conditions, off-by-one, null/undefined dereference, missing `await`, dropped error handling, removed guards or validations, broken callers of changed functions, races. Prefer real failure modes over style; every finding needs a concrete scenario in which the code misbehaves.\n\nWhen you are done, submit {submit} via the {REPORT_FINDINGS} tool, filling its fields as defined \u{2014} for each: the file path and start line, a severity, and a comment that states the issue and the concrete scenario in which the code misbehaves. Quality over quantity: include everything you genuinely believe is a real issue, and nothing you don't.\n\nAfter the tool call, also restate the findings in your final reply \u{2014} one line each, `file:line \u{2014} summary` \u{2014} so they stay visible in sessions that do not render tool output.\n",
        cap_tag = tag_cap(cap),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cell {
    Low,
    High,
    Xhigh,
    Max,
    Minimal,
}

pub fn recipe(cell: Cell, output: Output, agent: bool, cap: Option<Cap>) -> String {
    match cell {
        Cell::Low => low(output, cap),
        Cell::High => bugs_conventions(output, cap),
        Cell::Xhigh => bugs_conventions_xhigh(output, cap),
        Cell::Max => max_review(output, agent, cap),
        Cell::Minimal => minimal(cap),
    }
}

pub fn github_comment() -> String {
    format!(
        "\n\n## Posting to GitHub (--comment)\n\nThe `--comment` flag was passed. After producing the findings list, if the\nreview target is a GitHub PR, post each finding as an inline PR comment via\n`mcp__github_inline_comment__create_inline_comment` (one call per finding;\ninclude a suggestion block only when it fully fixes the issue). {SEVERITY_WORDS_COMMENT} If that tool\nis not available in this session, fall back to `gh api` (repos/{{owner}}/{{repo}}/pulls/{{pr}}/comments)\nor print the findings instead. If the target is not a PR, print the findings\nto the terminal and note that `--comment` was ignored.\n"
    )
}

pub fn gitlab_comment(merge_request: &str, project: Option<&str>) -> String {
    let repo = project.map(|project| format!(" -R {project}")).unwrap_or_default();
    let number = if merge_request.is_empty() { String::new() } else { format!(" {merge_request}") };
    let command = format!("glab mr note{number}{repo} -m \"<body>\"");
    let checkout = if project.is_some() { "" } else { " from inside that project's checkout" };
    format!(
        "\n\n## Posting to GitLab (--comment)\n\nThe `--comment` flag was passed. After producing the findings list, if the\nreview target is a GitLab merge request, post the findings as one general MR\nnote via `{command}`{checkout}\n(every finding with its file:line, the issue, and the suggested fix). {SEVERITY_WORDS_COMMENT} glab has no single verb for line-anchored\ncomments; those require `glab api projects/:id/merge_requests/:iid/discussions`,\nso post the general note unless the user asks for inline threads. If glab is\nnot available in this session, print the findings instead. If the target is\nnot an MR, print the findings to the terminal and note that `--comment` was\nignored.\n"
    )
}

pub fn apply_fixes(tool: bool, filtered: bool) -> String {
    let scope = if filtered { "" } else { ", whatever its kind or severity" };
    let finish = if tool {
        format!("Then {RE_REPORT}; after the call, give one line per skipped finding saying why.")
    } else {
        "Finish with a brief summary of what was fixed\nand what was skipped.".to_string()
    };
    format!(
        "\n\n## Applying fixes (--fix)\n\nThe `--fix` flag was passed. After producing the findings list, apply the\nfindings to the working tree instead of stopping at the report: fix each one\ndirectly{scope}.\nSkip any finding whose fix would change intended behavior, require changes well\noutside the reviewed diff, or that you judge to be a false positive \u{2014} note the\nskip rather than arguing with it. {finish}\n"
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestTarget {
    pub name: String,
    pub noun: &'static str,
    pub command: String,
    pub without_pr_diff: Option<String>,
    pub by_url: bool,
}

pub fn request_section(target: &RequestTarget, comment: bool, fix: bool, fork: bool) -> String {
    let RequestTarget { name, noun, command, without_pr_diff, by_url } = target;
    let could_not = format!("Could not read {name}: `{command}` was refused or failed");
    let fallback = if fix || *by_url {
        format!("If that leaves you without the diff, because a command was refused or failed, stop: post nothing, change no file, make no {REPORT_FINDINGS} call, and reply with only this sentence, word for word, and no list of findings, not even an empty one: \"{could_not}, so nothing was reviewed.\"")
    } else if comment {
        let lead = if fork {
            "Then open your final reply with this sentence, word for word".to_string()
        } else {
            format!("Then write this sentence, word for word, before the {REPORT_FINDINGS} call")
        };
        format!("If that leaves you without the diff, because a command was refused or failed, go on as if this section were not here: follow the instructions below, and post the findings as they say. {lead}: \"{could_not}, so this review and its comments are of the checked-out code.\"")
    } else {
        let lead = if fork {
            "Then open your final reply with these two sentences, word for word, above the findings, and keep the json fence where the output below shows one".to_string()
        } else {
            format!("Then write these two sentences, word for word, before the {REPORT_FINDINGS} call")
        };
        format!("If that leaves you without the diff, because a command was refused or failed, run the `git diff` commands below as if no target had been passed, and review the checked-out branch instead. {lead}: \"{could_not}. This review is of the checked-out branch instead, which may not be that {noun}.\"\n\nTwo cases end the review instead: the command answers that there is no such {noun}, or, falling back, you find that the checked-out branch has no diff. Then reply with only one sentence that says which, and no list of findings, not even an empty one, and make no {REPORT_FINDINGS} call.")
    };
    let other_repo = if *by_url { ", or of another repository" } else { "" };
    let fix_note = if fix {
        " Apply a fix only to a file that already has the diff's added lines, and list every other finding as skipped."
    } else {
        ""
    };
    let gh_fallback = without_pr_diff
        .as_deref()
        .map(|command| format!("\nSome sessions have a gh with no `pr diff` command. Only if gh itself says so, run this in its place, alone too:\n\n```\n{command}\n```\n"))
        .unwrap_or_default();
    format!(
        "That target is {name}, and its own diff is this review's scope. Get the diff with this command, run alone, with nothing chained, piped or redirected:\n\n```\n{command}\n```\n\nIt replaces every `git diff` command that the instructions below give for gathering the diff. This checkout may be on another branch{other_repo}, and must stay as it is: before you lean on a file here for context, check that it already has the diff's added lines, and where it does not, judge from the diff alone and report nothing from that file. If you start subagents, give each one the diff itself and this warning: they see none of this.{fix_note}\n{gh_fallback}\n{fallback}\n\nUse the quoted words only where you could not read the diff. Where you did read it, leave them out altogether.\n\n"
    )
}
