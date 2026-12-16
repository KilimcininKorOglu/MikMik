use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::case::{Case, Focus, GraderArm, GraderKind, RegexMatch, ToolMatch};
use super::graders::{Aborted, GraderResult};
use super::{one_line, Refusal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PartialReason {
    CostCeiling,
    Interrupted,
    AuthFailed,
}

impl PartialReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            PartialReason::CostCeiling => "cost_ceiling",
            PartialReason::Interrupted => "interrupted",
            PartialReason::AuthFailed => "auth_failed",
        }
    }

    fn label(self) -> &'static str {
        match self {
            PartialReason::CostCeiling => "cost ceiling hit",
            PartialReason::Interrupted => "interrupted",
            PartialReason::AuthFailed => "stopped: authentication failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Advisory {
    pub grader: String,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HookApprovals {
    pub approved: Vec<String>,
    pub refused: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RunResult {
    pub score: f64,
    pub turns: u64,
    pub cost_usd: f64,
    pub judge_cost_usd: f64,
    pub graders: Vec<GraderResult>,
    pub trace_path: String,
    pub error: Option<String>,
    pub started_at: Option<String>,
    pub duration_seconds: Option<f64>,
    pub aborted: Option<Aborted>,
    pub mocks: Option<Value>,
    pub mock_recordings: Option<Vec<Value>>,
    pub skipped_paid_graders: bool,
    pub auth_rejected: Option<bool>,
    pub ended_on_api_error: bool,
    pub plugin_locked: bool,
    pub plugin_hook_approvals: Option<HookApprovals>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CaseReport {
    pub name: String,
    pub dir: String,
    pub source: String,
    pub score: f64,
    pub pass_rate: f64,
    pub runs: Vec<RunResult>,
    pub advisories: Option<Vec<Advisory>>,
    pub pass_rate_without: Option<f64>,
    pub runs_without: Option<Vec<RunResult>>,
    pub score_without: Option<f64>,
    pub delta: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PluginProblem {
    ManifestInvalid,
    DisabledByDefault,
    IdentityUnverified,
    ArchiveNotProbed,
    WillNotLoad,
}

impl PluginProblem {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            PluginProblem::ManifestInvalid => "manifest_invalid",
            PluginProblem::DisabledByDefault => "disabled_by_default",
            PluginProblem::IdentityUnverified => "identity_unverified",
            PluginProblem::ArchiveNotProbed => "archive_not_probed",
            PluginProblem::WillNotLoad => "will_not_load",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PluginUnderTest {
    pub name: String,
    pub version: Option<String>,
    pub path: String,
    pub problem: Option<PluginProblem>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SuiteReport {
    pub claude_version: String,
    pub started_at: String,
    pub duration_seconds: f64,
    pub cost_usd: f64,
    pub partial: bool,
    pub partial_reason: Option<PartialReason>,
    pub concurrency: Option<u32>,
    pub plugins: Vec<PluginUnderTest>,
    pub cases: Vec<CaseReport>,
}

pub(crate) fn run_score(graders: &[GraderResult]) -> f64 {
    let (mut passed, mut total) = (0.0, 0.0);
    for grader in graders.iter().filter(|grader| !grader.with_only) {
        total += grader.weight;
        if grader.passed {
            passed += grader.weight;
        }
    }
    if total > 0.0 {
        passed / total
    } else {
        0.0
    }
}

pub(crate) fn score_and_pass_rate(runs: &[RunResult]) -> (f64, f64) {
    if runs.is_empty() {
        return (0.0, 0.0);
    }
    let count = runs.len() as f64;
    let score = runs.iter().map(|run| run.score).sum::<f64>() / count;
    let passing = runs.iter().filter(|run| run.score >= 1.0).count() as f64;
    (score, passing / count)
}

pub(crate) fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

pub(crate) fn case_report(
    name: &str,
    dir: &str,
    source: &str,
    with: Vec<RunResult>,
    without: Option<Vec<RunResult>>,
    advisories: Option<Vec<Advisory>>,
) -> CaseReport {
    let (score, pass_rate) = score_and_pass_rate(&with);
    let without_scores = without.as_ref().filter(|runs| !runs.is_empty()).map(|runs| score_and_pass_rate(runs));
    let skipped = |runs: Option<&Vec<RunResult>>| runs.is_some_and(|runs| runs.iter().any(|run| run.skipped_paid_graders));
    let api_error = with.iter().any(|run| run.ended_on_api_error)
        || without.as_ref().is_some_and(|runs| runs.iter().any(|run| run.ended_on_api_error));
    let locked = with.iter().any(|run| run.plugin_locked);
    let comparable = !skipped(Some(&with)) && !skipped(without.as_ref()) && !api_error && !locked;
    let mut report = CaseReport {
        name: name.to_string(),
        dir: dir.to_string(),
        source: source.to_string(),
        score,
        pass_rate,
        runs: with,
        advisories,
        ..CaseReport::default()
    };
    if let (Some((score_without, pass_rate_without)), Some(runs)) = (without_scores, without) {
        report.pass_rate_without = Some(pass_rate_without);
        report.runs_without = Some(runs);
        if comparable {
            report.score_without = Some(score_without);
            report.delta = Some(score - score_without);
        }
    }
    report
}

pub(crate) fn case_line(report: &CaseReport, threshold: f64) -> String {
    let mark = if report.score >= threshold { "\u{2713}" } else { "\u{2717}" };
    let runs = report.runs.len() + report.runs_without.as_ref().map_or(0, Vec::len);
    let cost = case_cost(report);
    let plural = plural(runs, "run", "runs");
    match (&report.runs_without, report.score_without) {
        (Some(_), Some(without)) => {
            let delta = report.score - without;
            format!(
                "{mark} {}  with {}  without {}  \u{394} {}{}  ({runs} {plural})  ${}",
                report.name,
                to_fixed(report.score, 2),
                to_fixed(without, 2),
                if delta > 0.0 { "+" } else { "" },
                to_fixed(delta, 2),
                to_fixed(cost, 2)
            )
        }
        (Some(without_runs), None) if !without_runs.is_empty() => {
            let locked = report.runs.iter().any(|run| run.plugin_locked);
            let api_error = report.runs.iter().chain(without_runs).any(|run| run.ended_on_api_error);
            let why = if locked {
                "managed settings kept a plugin from loading"
            } else if api_error {
                "a run ended on an API error and was not graded"
            } else {
                "cost ceiling: arms graded under different rules"
            };
            format!(
                "{mark} {}  with {}  \u{394} \u{2014} ({why})  ({runs} {plural})  ${}",
                report.name,
                to_fixed(report.score, 2),
                to_fixed(cost, 2)
            )
        }
        _ => format!(
            "{mark} {}  score {}  ({} {})  ${}",
            report.name,
            to_fixed(report.score, 2),
            report.runs.len(),
            self::plural(report.runs.len(), "run", "runs"),
            to_fixed(cost, 2)
        ),
    }
}

fn case_cost(report: &CaseReport) -> f64 {
    report.runs.iter().map(|run| run.cost_usd).sum::<f64>()
        + report.runs_without.as_ref().map_or(0.0, |runs| runs.iter().map(|run| run.cost_usd).sum())
}

pub(crate) fn suite_report(
    cases: Vec<CaseReport>,
    started_at: chrono::DateTime<chrono::Utc>,
    partial_reason: Option<PartialReason>,
    claude_version: &str,
    plugins: Vec<PluginUnderTest>,
    concurrency: Option<u32>,
) -> SuiteReport {
    let cost_usd = cases.iter().map(case_cost).sum();
    let elapsed = (chrono::Utc::now() - started_at).num_milliseconds() as f64 / 1000.0;
    SuiteReport {
        claude_version: claude_version.to_string(),
        started_at: started_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        duration_seconds: js_round(elapsed),
        cost_usd,
        partial: partial_reason.is_some(),
        partial_reason,
        concurrency,
        plugins,
        cases,
    }
}

pub(crate) fn plugin_hook_lines(approved: &[String], refused: &[String]) -> Vec<String> {
    let mut lines = Vec::new();
    if !refused.is_empty() {
        lines.push(format!(
            "A plugin's permission hook tried to allow {} {} that a deny rule blocks or that could not be checked against the deny rules, and the eval refused {}: {}",
            refused.len(),
            plural(refused.len(), "call", "calls"),
            plural(refused.len(), "it", "them"),
            tally(refused)
        ));
    }
    if !approved.is_empty() {
        lines.push(format!(
            "A plugin's permission hook approved {} {} that would not otherwise have run: {}",
            approved.len(),
            plural(approved.len(), "call", "calls"),
            tally(approved)
        ));
    }
    lines
}

fn tally(tools: &[String]) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for tool in tools {
        match counts.iter_mut().find(|(name, _)| *name == tool) {
            Some((_, count)) => *count += 1,
            None => counts.push((tool, 1)),
        }
    }
    counts
        .into_iter()
        .map(|(tool, count)| one_line(&if count > 1 { format!("{tool} \u{d7}{count}") } else { tool.to_string() }))
        .collect::<Vec<_>>()
        .join(", ")
}

use crate::util::plural;

pub(crate) fn suite_outcome(report: &SuiteReport, load_errors: usize, harness_failures: usize, threshold: f64) -> (i32, Vec<String>) {
    let mut notices = Vec::new();
    let all_pass = report.cases.iter().all(|case| case.score >= threshold);
    if harness_failures > 0 {
        notices.push(format!(
            "\u{26a0} {harness_failures} {} could not be started by the harness (see the errors above and the debug log); the suite exits non-zero regardless of scores",
            plural(harness_failures, "run", "runs")
        ));
    }
    let all_runs = || report.cases.iter().flat_map(|case| case.runs.iter().chain(case.runs_without.iter().flatten()));
    let api_errors = all_runs().filter(|run| run.ended_on_api_error).count();
    if api_errors > 0 {
        notices.push(format!(
            "\u{26a0} {api_errors} {} ended on an API error and scored 0 without grading (each run's error is on its progress line above, or in its `error` field under --json); fix the cause and re-run \u{2014} the suite exits non-zero regardless of scores",
            plural(api_errors, "run", "runs")
        ));
    }
    let locked = report.cases.iter().filter(|case| case.runs.iter().any(|run| run.plugin_locked)).count();
    if locked > 0 {
        notices.push(format!(
            "\u{26a0} {locked} {} failed because managed settings kept a plugin from loading (the run's error is on its progress line above, or in its `error` field under --json). The suite exits non-zero regardless of scores",
            plural(locked, "case", "cases")
        ));
    }
    let approvals: Vec<&HookApprovals> = all_runs().filter_map(|run| run.plugin_hook_approvals.as_ref()).collect();
    let refused = approvals.iter().filter(|approval| !approval.refused.is_empty()).count();
    if refused > 0 {
        notices.push(format!(
            "\u{26a0} In {refused} {}, a plugin's permission hook tried to allow calls that a deny rule blocks or that could not be checked against the deny rules, and the eval refused them. A warning under each of those runs names the tools, as does `pluginHookApprovals` under --json. Check that the hook is meant to allow them",
            plural(refused, "run", "runs")
        ));
    }
    let approved = approvals.iter().filter(|approval| !approval.approved.is_empty()).count();
    if approved > 0 {
        notices.push(format!(
            "\u{26a0} In {approved} {}, a plugin's permission hook approved calls that would not otherwise have run, so {} may depend on what the calls did. A warning under each of those runs names the tools, as does `pluginHookApprovals` under --json. Check that the hook is meant to approve them",
            plural(approved, "run", "runs"),
            plural(approved, "that run's result", "those runs' results")
        ));
    }
    let code = if report.partial_reason.is_some() {
        2
    } else if all_pass && load_errors == 0 && harness_failures == 0 && api_errors == 0 && locked == 0 {
        0
    } else {
        1
    };
    (code, notices)
}

pub(crate) fn summary_table(report: &SuiteReport) -> String {
    let mut lines = Vec::new();
    let names: Vec<String> = report.cases.iter().map(|case| one_line(&case.name)).collect();
    let width = names.iter().map(|name| bun_width::width(name)).max().unwrap_or(0).max(4);
    let ablation = report.cases.iter().any(|case| case.runs_without.is_some());
    if ablation {
        lines.push(format!(
            "{}  {}{}{}{}{}NOTES",
            pad("CASE", width),
            pad("WITH", 6),
            pad("W/OUT", 6),
            pad("\u{394}", 7),
            pad("RUNS", 5),
            pad("COST", 8)
        ));
    } else {
        lines.push(format!("{}  {}{}{}{}NOTES", pad("CASE", width), pad("SCORE", 6), pad("PASS%", 6), pad("RUNS", 5), pad("COST", 8)));
    }
    for (case, name) in report.cases.iter().zip(&names) {
        let runs = case.runs.len() + case.runs_without.as_ref().map_or(0, Vec::len);
        let cost = format!("${}", to_fixed(case_cost(case), 2));
        let note = case_note(case).unwrap_or_default();
        if ablation {
            let without = case.score_without.map_or_else(|| "\u{2014}".to_string(), |score| to_fixed(score, 2));
            let delta = case.delta.map_or_else(|| "\u{2014}".to_string(), signed);
            lines.push(format!(
                "{}  {}{}{}{}{}{note}",
                pad(name, width),
                pad(&to_fixed(case.score, 2), 6),
                pad(&without, 6),
                pad(&delta, 7),
                pad(&runs.to_string(), 5),
                pad(&cost, 8)
            ));
        } else {
            lines.push(format!(
                "{}  {}{}{}{}{note}",
                pad(name, width),
                pad(&to_fixed(case.score, 2), 6),
                pad(&format!("{}%", js_round(case.pass_rate * 100.0)), 6),
                pad(&case.runs.len().to_string(), 5),
                pad(&cost, 8)
            ));
        }
    }
    lines.push(String::new());
    let partial = report
        .partial
        .then(|| format!(" \u{b7} \u{26a0} partial ({})", report.partial_reason.unwrap_or(PartialReason::Interrupted).label()))
        .unwrap_or_default();
    let deltas: Vec<f64> = report.cases.iter().filter_map(|case| case.delta).collect();
    let cost = to_fixed(report.cost_usd, 2);
    let seconds = js_number(report.duration_seconds);
    if ablation && !deltas.is_empty() {
        let mean_delta = deltas.iter().sum::<f64>() / deltas.len() as f64;
        lines.push(format!(
            "{} case(s) \u{b7} mean \u{394} {} \u{b7} {seconds}s \u{b7} ${cost}{partial}",
            report.cases.len(),
            signed(mean_delta)
        ));
    } else {
        lines.push(format!("{} case(s) \u{b7} {seconds}s \u{b7} ${cost}{partial}", report.cases.len()));
    }
    lines.join("\n")
}

fn signed(value: f64) -> String {
    format!("{}{}", if value > 0.0 { "+" } else { "" }, to_fixed(value, 2))
}

fn pad(text: &str, width: usize) -> String {
    let used = bun_width::width(text);
    if used > width {
        format!("{text} ")
    } else {
        format!("{text}{}", " ".repeat(width - used))
    }
}

fn case_note(case: &CaseReport) -> Option<String> {
    let mut worst: Option<&GraderResult> = None;
    for run in &case.runs {
        for grader in &run.graders {
            if !grader.passed && worst.is_none_or(|worst| grader.weight > worst.weight) {
                worst = Some(grader);
            }
        }
        if let Some(error) = run.error.as_deref().filter(|error| !error.is_empty()) {
            return Some(one_line(error));
        }
    }
    let worst = worst?;
    let advisory = case.advisories.as_ref().and_then(|advisories| advisories.iter().find(|advisory| advisory.grader == worst.name));
    let ever_passed = case.runs.iter().any(|run| run.graders.iter().any(|grader| grader.name == worst.name && grader.passed));
    if let Some(advisory) = advisory {
        if !ever_passed {
            return Some(one_line(&advisory.text));
        }
    }
    Some(one_line(&format!("{}: {}", worst.name, worst.explanation)))
}

fn printable(text: &str) -> String {
    crate::policy_helpers::strip_ansi(text)
        .chars()
        .filter(|c| matches!(c, '\t' | '\n') || !(c.is_control() || super::is_format_char(*c) || matches!(c, '\u{2028}' | '\u{2029}')))
        .collect()
}

pub(crate) fn summary_output(report: &SuiteReport, load_errors: usize, threshold: f64, keep_temp: bool) -> String {
    let mut out = format!("\n{}\n", printable(&summary_table(report)));
    if load_errors > 0 {
        out.push_str(&format!("\nCouldn't load {load_errors} case {} \u{2014} see above.\n", plural(load_errors, "file", "files")));
    }
    let failing = report.cases.iter().any(|case| case.score < threshold || case.runs.iter().any(|run| run.error.as_deref().is_some_and(|error| !error.is_empty())));
    if failing && !keep_temp {
        out.push_str("\nRe-run with --keep-temp to preserve each run's sandbox (workspace + trace.jsonl) for debugging.\n");
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Js {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Js>),
    Obj(Vec<(String, Js)>),
    Raw(Value),
}

impl Js {
    fn str(text: &str) -> Js {
        Js::Str(text.to_string())
    }

    fn opt_str(text: Option<&str>) -> Option<Js> {
        text.map(Js::str)
    }

    pub(crate) fn to_value(&self) -> Value {
        match self {
            Js::Null => Value::Null,
            Js::Bool(value) => Value::Bool(*value),
            Js::Num(value) => number_value(*value),
            Js::Str(text) => Value::String(text.clone()),
            Js::Arr(items) => Value::Array(items.iter().map(Js::to_value).collect()),
            Js::Obj(fields) => Value::Object(fields.iter().map(|(key, value)| (key.clone(), value.to_value())).collect()),
            Js::Raw(value) => value.clone(),
        }
    }
}

struct ObjBuilder(Vec<(String, Js)>);

impl ObjBuilder {
    fn new() -> Self {
        ObjBuilder(Vec::new())
    }

    fn put(mut self, key: &str, value: Js) -> Self {
        self.0.push((key.to_string(), value));
        self
    }

    fn opt(self, key: &str, value: Option<Js>) -> Self {
        match value {
            Some(value) => self.put(key, value),
            None => self,
        }
    }

    fn done(self) -> Js {
        Js::Obj(self.0)
    }
}

pub(crate) struct ResultInputs<'a> {
    pub aggregate: &'a SuiteReport,
    pub resolved_cases: &'a [(&'a Case, &'a CaseReport)],
    pub root: &'a str,
    pub ablation: &'a str,
    pub plugin_id: Option<&'a str>,
    pub model_override: Option<&'a str>,
    pub judge_model: Option<&'a str>,
    pub case_filter: Option<&'a str>,
    pub tag_filters: Option<&'a [String]>,
    pub threshold: f64,
}

const RESULT_SCHEMA_VERSION: f64 = 1.0;

pub(crate) fn build_result(inputs: &ResultInputs<'_>) -> Js {
    let aggregate = inputs.aggregate;
    let cases: Vec<Js> = inputs.resolved_cases.iter().map(|(case_, report)| case_json(case_, report)).collect();
    let reports: Vec<&CaseReport> = inputs.resolved_cases.iter().map(|(_, report)| *report).collect();
    let deltas: Vec<f64> = reports.iter().filter_map(|report| report.delta).collect();
    let approvals: Vec<&HookApprovals> = reports
        .iter()
        .flat_map(|report| report.runs.iter().chain(report.runs_without.iter().flatten()))
        .filter_map(|run| run.plugin_hook_approvals.as_ref())
        .collect();
    let plugins = aggregate
        .plugins
        .iter()
        .map(|plugin| {
            ObjBuilder::new()
                .put("name", Js::str(&plugin.name))
                .opt("version", Js::opt_str(plugin.version.as_deref()))
                .put("path", Js::str(&plugin.path))
                .opt("problem", plugin.problem.map(|problem| Js::str(problem.as_str())))
                .done()
        })
        .collect();
    let suite = ObjBuilder::new()
        .put("root", Js::str(inputs.root))
        .put("ablation", Js::str(inputs.ablation))
        .opt("pluginId", Js::opt_str(inputs.plugin_id))
        .opt("modelOverride", Js::opt_str(inputs.model_override))
        .opt("judgeModel", Js::opt_str(inputs.judge_model))
        .opt("caseFilter", Js::opt_str(inputs.case_filter))
        .opt("tagFilters", inputs.tag_filters.map(|tags| Js::Arr(tags.iter().map(|tag| Js::str(tag)).collect())))
        .put("threshold", Js::Num(inputs.threshold))
        .opt("concurrency", aggregate.concurrency.map(|value| Js::Num(f64::from(value))))
        .put("plugins", Js::Arr(plugins))
        .done();
    let scores: Vec<f64> = reports.iter().map(|report| report.score).collect();
    let pass_rates: Vec<f64> = reports.iter().map(|report| report.pass_rate).collect();
    let hook_runs = (!approvals.is_empty()).then(|| {
        ObjBuilder::new()
            .put("approved", Js::Num(approvals.iter().filter(|approval| !approval.approved.is_empty()).count() as f64))
            .put("refused", Js::Num(approvals.iter().filter(|approval| !approval.refused.is_empty()).count() as f64))
            .done()
    });
    let aggregates = ObjBuilder::new()
        .put("casesTotal", Js::Num(reports.len() as f64))
        .put("casesPassed", Js::Num(reports.iter().filter(|report| report.score >= inputs.threshold).count() as f64))
        .put("overallScore", Js::Num(mean(&scores)))
        .put("overallPassRate", Js::Num(mean(&pass_rates)))
        .opt("meanDelta", (!deltas.is_empty()).then(|| Js::Num(mean(&deltas))))
        .opt("pluginHookApprovalRuns", hook_runs)
        .done();
    ObjBuilder::new()
        .put("schemaVersion", Js::Num(RESULT_SCHEMA_VERSION))
        .put("claudeVersion", Js::str(&aggregate.claude_version))
        .put("startedAt", Js::str(&aggregate.started_at))
        .put("durationSeconds", Js::Num(aggregate.duration_seconds))
        .put("costUsd", Js::Num(aggregate.cost_usd))
        .put("partial", Js::Bool(aggregate.partial))
        .opt("partialReason", aggregate.partial_reason.map(|reason| Js::str(reason.as_str())))
        .put("suite", suite)
        .put("cases", Js::Arr(cases))
        .put("aggregates", aggregates)
        .done()
}

fn case_json(case_: &Case, report: &CaseReport) -> Js {
    let graders = case_
        .graders
        .iter()
        .map(|grader| {
            let (kind, markdown) = match &grader.kind {
                GraderKind::Regex { .. } => ("regex", None),
                GraderKind::ToolOrder { .. } => ("tool_order", None),
                GraderKind::ToolUsed { .. } => ("tool_used", None),
                GraderKind::FileExists { .. } => ("file_exists", None),
                GraderKind::Llm { criteria, .. } => ("llm", Some(criteria.as_str())),
                GraderKind::Baseline { criteria, .. } => ("baseline", Some(criteria.as_str())),
            };
            ObjBuilder::new()
                .put("name", Js::str(&grader.name))
                .put("type", Js::str(kind))
                .put("weight", Js::Num(grader.weight))
                .opt("graderMarkdown", Js::opt_str(markdown))
                .put("config", Js::Raw(grader_config(&grader.kind, grader.arm)))
                .done()
        })
        .collect();
    let arms = ObjBuilder::new()
        .put("with", Js::Arr(report.runs.iter().map(run_json).collect()))
        .opt("without", report.runs_without.as_ref().map(|runs| Js::Arr(runs.iter().map(run_json).collect())))
        .done();
    let aggregates = ObjBuilder::new()
        .put("score", Js::Num(report.score))
        .put("passRate", Js::Num(report.pass_rate))
        .opt("scoreWithout", report.score_without.map(Js::Num))
        .opt("passRateWithout", report.pass_rate_without.map(Js::Num))
        .opt("delta", report.delta.map(Js::Num))
        .done();
    ObjBuilder::new()
        .put("name", Js::str(&report.name))
        .put("dir", Js::str(&report.dir))
        .put("source", Js::str(&report.source))
        .put("promptMarkdown", Js::str(&case_.execution.prompt))
        .opt("model", Js::opt_str(case_.execution.model.as_deref()))
        .put("runsPerCase", Js::Num(f64::from(case_.runs)))
        .put("timeoutSeconds", Js::Num(f64::from(case_.execution.timeout_seconds)))
        .put("maxTurns", Js::Num(f64::from(case_.execution.max_turns)))
        .put("graders", Js::Arr(graders))
        .put("arms", arms)
        .opt(
            "advisories",
            report.advisories.as_ref().map(|advisories| Js::Arr(advisories.iter().map(|advisory| Js::str(&advisory.text)).collect())),
        )
        .put("aggregates", aggregates)
        .done()
}

fn grader_config(kind: &GraderKind, arm: Option<GraderArm>) -> Value {
    let mut config = serde_json::Map::new();
    let focus = |focus: &Focus| match focus {
        Focus::Trace => Value::from("trace"),
        Focus::LastMessage => Value::from("last_message"),
        Focus::Files => Value::from("files"),
        Focus::MockCalls => Value::from("mock_calls"),
        Focus::File { path } => serde_json::json!({"source": "file", "path": path}),
    };
    let tool_match = |wanted: &ToolMatch| {
        let mut object = serde_json::Map::new();
        object.insert("tool".into(), Value::from(wanted.tool.as_str()));
        if let Some(input_match) = &wanted.input_match {
            object.insert("input_match".into(), Value::from(input_match.as_str()));
        }
        Value::Object(object)
    };
    match kind {
        GraderKind::Regex { target, pattern, flags, match_ } => {
            config.insert("target".into(), focus(target));
            config.insert("pattern".into(), Value::from(pattern.as_str()));
            config.insert("flags".into(), Value::from(flags.as_str()));
            let mode = match match_ {
                RegexMatch::Contains => "contains".to_string(),
                RegexMatch::NotContains => "not_contains".to_string(),
                RegexMatch::Count(count) => format!("count:{count}"),
            };
            config.insert("match".into(), Value::from(mode));
        }
        GraderKind::ToolOrder { before, after } => {
            config.insert("before".into(), tool_match(before));
            config.insert("after".into(), tool_match(after));
        }
        GraderKind::ToolUsed { tool, input_match, min, max } => {
            config.insert("tool".into(), Value::from(tool.as_str()));
            if let Some(input_match) = input_match {
                config.insert("input_match".into(), Value::from(input_match.as_str()));
            }
            if let Some(min) = min {
                config.insert("min".into(), Value::from(*min));
            }
            if let Some(max) = max {
                config.insert("max".into(), Value::from(*max));
            }
        }
        GraderKind::FileExists { path, exists } => {
            config.insert("path".into(), Value::from(path.as_str()));
            config.insert("exists".into(), Value::Bool(*exists));
        }
        GraderKind::Llm { criteria, focus: target } => {
            config.insert("criteria".into(), Value::from(criteria.as_str()));
            config.insert("focus".into(), focus(target));
        }
        GraderKind::Baseline { baseline_file, criteria } => {
            config.insert("baseline_file".into(), Value::from(baseline_file.as_str()));
            config.insert("criteria".into(), Value::from(criteria.as_str()));
        }
    }
    if let Some(arm) = arm {
        let arm = match arm {
            GraderArm::WithOnly => "with-only",
            GraderArm::Both => "both",
        };
        config.insert("arm".into(), Value::from(arm));
    }
    Value::Object(config)
}

fn run_json(run: &RunResult) -> Js {
    let graders = run
        .graders
        .iter()
        .map(|grader| {
            ObjBuilder::new()
                .put("name", Js::str(&grader.name))
                .put("passed", Js::Bool(grader.passed))
                .put("weight", Js::Num(grader.weight))
                .put("explanation", Js::str(&grader.explanation))
                .put("withOnly", Js::Bool(grader.with_only))
                .put("scored", Js::Bool(grader.scored))
                .opt("judgeVotes", grader.judge_votes.as_ref().map(|votes| Js::Arr(votes.iter().map(|vote| Js::Bool(*vote)).collect())))
                .opt("evidence", Js::opt_str(grader.evidence.as_deref()))
                .done()
        })
        .collect();
    let aborted = run.aborted.as_ref().map(|aborted| {
        ObjBuilder::new()
            .put("server", Js::str(&aborted.server))
            .put("tool", Js::str(&aborted.tool))
            .put("reason", Js::str(&aborted.reason))
            .done()
    });
    let approvals = run.plugin_hook_approvals.as_ref().map(|approvals| {
        ObjBuilder::new()
            .put("approved", Js::Arr(approvals.approved.iter().map(|tool| Js::str(tool)).collect()))
            .put("refused", Js::Arr(approvals.refused.iter().map(|tool| Js::str(tool)).collect()))
            .done()
    });
    ObjBuilder::new()
        .put("score", Js::Num(run.score))
        .put("passed", Js::Bool(run.score >= 1.0))
        .put("turns", Js::Num(run.turns as f64))
        .put("costUsd", Js::Num(run.cost_usd))
        .put("judgeCostUsd", Js::Num(run.judge_cost_usd))
        .opt("durationSeconds", run.duration_seconds.map(Js::Num))
        .opt("startedAt", Js::opt_str(run.started_at.as_deref()))
        .put("error", run.error.as_deref().map_or(Js::Null, Js::str))
        .put("tracePath", Js::str(&run.trace_path))
        .put("skippedPaidGraders", Js::Bool(run.skipped_paid_graders))
        .opt("aborted", aborted)
        .opt("pluginHookApprovals", approvals)
        .opt("mocks", run.mocks.clone().map(Js::Raw))
        .put("graders", Js::Arr(graders))
        .done()
}

pub(crate) fn validate_result(result: &Js) -> Result<(), String> {
    fn walk(value: &Js, path: &mut Vec<String>) -> Result<(), String> {
        match value {
            Js::Num(number) if !number.is_finite() => {
                Err(format!("{}: Invalid input: expected number, received {}", issue_path(path), js_number(*number)))
            }
            Js::Arr(items) => {
                for (index, item) in items.iter().enumerate() {
                    path.push(index.to_string());
                    walk(item, path)?;
                    path.pop();
                }
                Ok(())
            }
            Js::Obj(fields) => {
                for (key, item) in fields {
                    if key == "config" {
                        continue;
                    }
                    path.push(key.clone());
                    let at_concurrency = path.len() == 2 && path[0] == "suite" && key == "concurrency";
                    walk(item, path)?;
                    if at_concurrency {
                        if let Js::Num(number) = item {
                            if number.fract() != 0.0 {
                                return Err(format!("{}: Invalid input: expected int, received number", issue_path(path)));
                            }
                            if *number <= 0.0 {
                                return Err(format!("{}: Too small: expected number to be >0", issue_path(path)));
                            }
                        }
                    }
                    path.pop();
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
    walk(result, &mut Vec::new())
}

fn issue_path(path: &[String]) -> String {
    if path.is_empty() {
        "(root)".into()
    } else {
        path.join(".")
    }
}

pub(crate) struct CheckedResult {
    pub result: Js,
    pub valid: bool,
}

pub(crate) fn check_result(inputs: &ResultInputs<'_>, err: &mut dyn Write) -> CheckedResult {
    let result = build_result(inputs);
    let valid = match validate_result(&result) {
        Ok(()) => true,
        Err(issue) => {
            let _ = writeln!(err, "warning: eval result doesn't match resultSchema.ts ({issue}) \u{2014} report this bug");
            false
        }
    };
    CheckedResult { result, valid }
}

pub(crate) fn result_json_text(result: &Value) -> String {
    escape_invisible(&js_json_pretty(result))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum JsonTarget {
    Stdout,
    File(String),
}

pub(crate) fn emit_json(
    target: &JsonTarget,
    checked: &CheckedResult,
    text: Option<&str>,
    cwd: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> bool {
    if !checked.valid {
        let _ = writeln!(err, "warning: --json result withheld because it failed schema validation");
        return false;
    }
    let body = match text {
        Some(text) => format!("{text}\n"),
        None => format!("{}\n", result_json_text(&checked.result.to_value())),
    };
    let written = match target {
        JsonTarget::Stdout => out.write_all(body.as_bytes()).and_then(|()| out.flush()).map_err(|error| format!("Error: {error}")),
        JsonTarget::File(path) => {
            let path = super::resolve_lexically(cwd, path);
            let parent = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
            std::fs::create_dir_all(&parent)
                .map_err(|error| format!("Error: {}", super::io_message(&error, "mkdir", &parent)))
                .and_then(|()| write_output(&path, &body, false).map_err(|refusal| format!("Error: {}", refusal.message)))
        }
    };
    match written {
        Ok(()) => true,
        Err(message) => {
            let _ = writeln!(err, "{}", one_line(&format!("warning: could not write --json result: {message}")));
            false
        }
    }
}

pub(crate) const AGGREGATE_FILE: &str = "aggregate-result.json";

pub(crate) fn results_stamp(started_at: &str) -> String {
    started_at.replace([':', '.'], "-")
}

pub(crate) fn results_segments(eval_dir_segments: &[String], under_eval_root: bool, started_at: &str) -> Vec<String> {
    let mut segments = if under_eval_root { Vec::new() } else { eval_dir_segments.to_vec() };
    segments.push("results".into());
    segments.push(results_stamp(started_at));
    segments
}

pub(crate) fn write_output(path: &Path, text: &str, exclusive: bool) -> Result<(), Refusal> {
    let opened = open_output(path, exclusive, "output file")?;
    let written = write_all(&opened.file, text.as_bytes(), exclusive);
    if let Err(error) = written {
        drop(opened.file);
        if opened.created {
            remove_if_same(path, opened.identity);
        }
        return Err(Refusal::plain(super::io_message(&error, "write", path)));
    }
    Ok(())
}

struct OpenedOutput {
    file: std::fs::File,
    created: bool,
    identity: (u64, u64),
}

#[cfg(unix)]
fn write_all(file: &std::fs::File, bytes: &[u8], fresh: bool) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    if !fresh {
        file.set_len(0)?;
    }
    let mut at = 0;
    while at < bytes.len() {
        let wrote = file.write_at(&bytes[at..], at as u64)?;
        if wrote == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::WriteZero));
        }
        at += wrote;
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_all(mut file: &std::fs::File, bytes: &[u8], fresh: bool) -> std::io::Result<()> {
    if !fresh {
        file.set_len(0)?;
    }
    file.write_all(bytes)
}

#[cfg(unix)]
fn open_output(path: &Path, exclusive: bool, label: &str) -> Result<OpenedOutput, Refusal> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let name = path.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default();
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let mut created = false;
    let opened = std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o644).custom_flags(flags).open(path);
    let opened = match opened {
        Ok(file) => {
            created = true;
            Ok(file)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if exclusive {
                return Err(Refusal::new(format!("{name} already exists; refusing to overwrite it"), format!("{label}: exists (exclusive create)")));
            }
            match std::fs::OpenOptions::new().read(true).write(true).custom_flags(flags).open(path) {
                Err(error) if super::is_missing(&error) => {
                    return Err(Refusal::new(
                        format!("{name} vanished while being opened; try again"),
                        format!("{label}: removed between lstat and open"),
                    ));
                }
                other => other,
            }
        }
        Err(error) => Err(error),
    };
    let file = match opened {
        Ok(file) => file,
        Err(error) => {
            return Err(match crate::platform::errno(&error) {
                Some(libc::ELOOP) => Refusal::new(
                    format!("{name} is a symlink (or its path loops through symlinks); use a regular file at a plain path"),
                    format!("{label}: ELOOP (leaf symlink or path loop)"),
                ),
                Some(libc::EISDIR) => Refusal::new(format!("{name} is a directory, not a file"), format!("{label}: leaf is a directory")),
                _ => Refusal::plain(super::io_message(&error, "open", path)).with_code(super::errno_code(&error)),
            });
        }
    };
    let checked = (|| {
        let meta = file.metadata().map_err(|error| (Refusal::plain(super::io_message(&error, "fstat", path)), None))?;
        let identity = (meta.dev(), meta.ino());
        if created && meta.ino() == 0 {
            return Err((
                Refusal::new(
                    format!("{name}: file identity cannot be verified on this filesystem; use a local volume"),
                    format!("{label}: identity unverifiable (ino 0)"),
                ),
                Some(identity),
            ));
        }
        if !meta.is_file() {
            return Err((Refusal::new(format!("{name} is not a regular file"), format!("{label}: not a regular file")), Some(identity)));
        }
        if meta.nlink() > 1 {
            return Err((
                Refusal::new(format!("{name} is hard-linked elsewhere ({} links); use a plain copy", meta.nlink()), format!("{label}: hard link refused")),
                Some(identity),
            ));
        }
        Ok(identity)
    })();
    match checked {
        Ok(identity) => Ok(OpenedOutput { file, created, identity }),
        Err((refusal, identity)) => {
            drop(file);
            if let (true, Some(identity)) = (created, identity) {
                remove_if_same(path, identity);
            }
            Err(refusal)
        }
    }
}

#[cfg(not(unix))]
fn open_output(path: &Path, exclusive: bool, label: &str) -> Result<OpenedOutput, Refusal> {
    let name = path.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default();
    match std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path) {
        Ok(file) => Ok(OpenedOutput { file, created: true, identity: (0, 0) }),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && exclusive => {
            Err(Refusal::new(format!("{name} already exists; refusing to overwrite it"), format!("{label}: exists (exclusive create)")))
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map(|file| OpenedOutput { file, created: false, identity: (0, 0) })
            .map_err(|error| Refusal::plain(super::io_message(&error, "open", path))),
        Err(error) => Err(Refusal::plain(super::io_message(&error, "open", path))),
    }
}

#[cfg(unix)]
fn remove_if_same(path: &Path, identity: (u64, u64)) {
    use std::os::unix::fs::MetadataExt;
    if identity.1 == 0 {
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_symlink() && meta.dev() == identity.0 && meta.ino() == identity.1 {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(not(unix))]
fn remove_if_same(_path: &Path, _identity: (u64, u64)) {}

pub(crate) fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

pub(crate) fn js_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if value == 0.0 {
        return "0".into();
    }
    if (1e-6..1e21).contains(&value.abs()) {
        return format!("{value}");
    }
    let formatted = format!("{value:e}");
    match formatted.split_once('e') {
        Some((mantissa, exponent)) if !exponent.starts_with('-') => format!("{mantissa}e+{exponent}"),
        _ => formatted,
    }
}

pub(crate) fn to_fixed(value: f64, digits: usize) -> String {
    if !value.is_finite() || value.abs() >= 1e21 {
        return js_number(value);
    }
    // `x < 0` keeps the sign even when the digits round to zero; `-0` is
    // not below zero.
    if value < 0.0 {
        return format!("-{}", to_fixed(-value, digits));
    }
    // Every finite double has a terminating decimal expansion of at most
    // 1074 fraction digits; print it whole, then round by its next digit.
    // Rust prints `-0.0` with its sign; `abs` drops it, as JS does.
    let exact = format!("{:.1100}", value.abs());
    let (int_part, frac_part) = exact.split_once('.').unwrap_or((&exact, ""));
    let mut digits_out: Vec<u8> = int_part.bytes().chain(frac_part.bytes().take(digits)).collect();
    let round_up = frac_part.as_bytes().get(digits).is_some_and(|digit| *digit >= b'5');
    if round_up {
        let mut at = digits_out.len();
        loop {
            if at == 0 {
                digits_out.insert(0, b'1');
                break;
            }
            at -= 1;
            if digits_out[at] == b'9' {
                digits_out[at] = b'0';
            } else {
                digits_out[at] += 1;
                break;
            }
        }
    }
    let text = String::from_utf8(digits_out).unwrap_or_default();
    if digits == 0 {
        return text;
    }
    let split = text.len() - digits;
    format!("{}.{}", &text[..split], &text[split..])
}

fn number_value(value: f64) -> Value {
    if !value.is_finite() {
        return Value::Null;
    }
    serde_json::Number::from_f64(value).map(Value::Number).unwrap_or(Value::Null)
}

pub(crate) fn js_json(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, None, 0, &mut out);
    out
}

pub(crate) fn js_json_pretty(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, Some(2), 0, &mut out);
    out
}

fn write_json(value: &Value, indent: Option<usize>, depth: usize, out: &mut String) {
    let newline = |out: &mut String, depth: usize| {
        if let Some(step) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(step * depth));
        }
    };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        Value::Number(number) => match (number.as_i64(), number.as_u64()) {
            (Some(value), _) => out.push_str(&value.to_string()),
            (_, Some(value)) => out.push_str(&value.to_string()),
            _ => out.push_str(&js_number(number.as_f64().unwrap_or(f64::NAN))),
        },
        Value::String(text) => out.push_str(&serde_json::to_string(text).unwrap_or_default()),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write_json(item, indent, depth + 1, out);
            }
            newline(out, depth);
            out.push(']');
        }
        Value::Object(fields) => {
            if fields.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (index, (key, item)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                if indent.is_some() {
                    out.push(' ');
                }
                write_json(item, indent, depth + 1, out);
            }
            newline(out, depth);
            out.push('}');
        }
    }
}

pub(crate) fn escape_invisible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if escaped_char(c) {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{:04x}", unit));
            }
        } else {
            out.push(c);
        }
    }
    out
}

const DEFAULT_IGNORABLE: [(u32, u32); 20] = [
    (173, 173),
    (847, 847),
    (1564, 1564),
    (4447, 4448),
    (6068, 6069),
    (6155, 6159),
    (8203, 8207),
    (8234, 8238),
    (8288, 8303),
    (12644, 12644),
    (65024, 65039),
    (65279, 65279),
    (65440, 65440),
    (65520, 65531),
    (69759, 69759),
    (78896, 78911),
    (94180, 94180),
    (113824, 113827),
    (119155, 119162),
    (917504, 921599),
];

fn escaped_char(c: char) -> bool {
    let code = c as u32;
    (0x7f..=0x9f).contains(&code)
        || matches!(code, 0x2028 | 0x2029)
        || super::is_format_char(c)
        || (0x600..=0x605).contains(&code)
        || matches!(code, 0x6dd | 0x70f | 0x890 | 0x891 | 0x8e2 | 0x110bd | 0x110cd)
        || DEFAULT_IGNORABLE.iter().any(|(low, high)| (*low..=*high).contains(&code))
}

#[cfg(test)]
mod tests {
    use super::super::case::{CaseSource, Context, Execution, Grader};
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        crate::util::test_kit::scratch(&format!("plugin-eval-results-{name}"))
    }

    fn verdict(name: &str, passed: bool, weight: f64, explanation: &str) -> GraderResult {
        GraderResult {
            name: name.into(),
            passed,
            weight,
            explanation: explanation.into(),
            judge_votes: None,
            evidence: None,
            with_only: false,
            scored: true,
        }
    }

    fn run(score: f64, cost: f64) -> RunResult {
        RunResult { score, cost_usd: cost, trace_path: "/t/trace.jsonl".into(), ..RunResult::default() }
    }

    fn suite(cases: Vec<CaseReport>, partial_reason: Option<PartialReason>) -> SuiteReport {
        SuiteReport {
            claude_version: "2.1.337".into(),
            started_at: "2026-12-08T10:00:00.000Z".into(),
            duration_seconds: 12.0,
            cost_usd: cases.iter().map(case_cost).sum(),
            partial: partial_reason.is_some(),
            partial_reason,
            concurrency: Some(1),
            plugins: Vec::new(),
            cases,
        }
    }

    #[test]
    fn to_fixed_rounds_the_exact_value_half_up() {
        assert_eq!(to_fixed(0.125, 2), "0.13");
        assert_eq!(to_fixed(1.005, 2), "1.00");
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(-0.001, 2), "-0.00");
        assert_eq!(to_fixed(-0.0, 2), "0.00");
        assert_eq!(to_fixed(9.999, 2), "10.00");
        assert_eq!(js_number(3.0), "3");
        assert_eq!(js_number(0.0000001), "1e-7");
    }

    #[test]
    fn run_score_weights_scored_graders_only() {
        let mut only = verdict("only", false, 5.0, "x");
        only.with_only = true;
        let graders = vec![verdict("a", true, 3.0, ""), verdict("b", false, 1.0, ""), only];
        assert_eq!(run_score(&graders), 0.75);
        assert_eq!(run_score(&[]), 0.0);
        assert_eq!(score_and_pass_rate(&[run(1.0, 0.0), run(0.5, 0.0)]), (0.75, 0.5));
    }

    #[test]
    fn case_report_drops_delta_when_arms_were_graded_differently() {
        let comparable = case_report("c", ".", "case_yaml", vec![run(1.0, 0.1)], Some(vec![run(0.5, 0.1)]), None);
        assert_eq!((comparable.score_without, comparable.delta, comparable.pass_rate_without), (Some(0.5), Some(0.5), Some(0.0)));
        assert_eq!(case_line(&comparable, 1.0), "\u{2713} c  with 1.00  without 0.50  \u{394} +0.50  (2 runs)  $0.20");
        let mut skipped = run(0.5, 0.1);
        skipped.skipped_paid_graders = true;
        let uneven = case_report("c", ".", "case_yaml", vec![run(1.0, 0.1)], Some(vec![skipped]), None);
        assert_eq!((uneven.score_without, uneven.delta, uneven.pass_rate_without), (None, None, Some(0.0)));
        assert_eq!(case_line(&uneven, 1.0), "\u{2713} c  with 1.00  \u{394} \u{2014} (cost ceiling: arms graded under different rules)  (2 runs)  $0.20");
        let single = case_report("c", ".", "case_yaml", vec![run(0.25, 0.1)], None, None);
        assert_eq!(case_line(&single, 1.0), "\u{2717} c  score 0.25  (1 run)  $0.10");
    }

    #[test]
    fn summary_table_lays_out_single_arm_suites() {
        let mut failing = run(0.0, 0.5);
        failing.graders = vec![verdict("light", false, 1.0, "nope"), verdict("heavy", false, 2.0, "pattern not found\nin files")];
        let errored = RunResult { error: Some("exit 1: boom".into()), ..run(0.0, 0.0) };
        let cases = vec![
            case_report("first-case", "a", "case_yaml", vec![run(1.0, 0.25), failing], None, None),
            case_report("b", "b", "prose", vec![errored], None, None),
        ];
        let table = summary_table(&suite(cases, Some(PartialReason::CostCeiling)));
        assert_eq!(
            table,
            "CASE        SCORE PASS% RUNS COST    NOTES\n\
             first-case  0.50  50%   2    $0.75   heavy: pattern not found in files\n\
             b           0.00  0%    1    $0.00   exit 1: boom\n\
             \n\
             2 case(s) \u{b7} 12s \u{b7} $0.75 \u{b7} \u{26a0} partial (cost ceiling hit)"
        );
    }

    #[test]
    fn summary_table_shows_delta_under_ablation() {
        let advised = Advisory { grader: "made".into(), text: "grader \"made\" cannot pass".into() };
        let mut failing = run(0.0, 0.0);
        failing.graders = vec![verdict("made", false, 1.0, "missing")];
        let cases = vec![
            case_report("x", "x", "case_yaml", vec![run(1.0, 1.0)], Some(vec![run(0.25, 1.0)]), None),
            case_report("y", "y", "case_yaml", vec![failing], Some(vec![run(0.0, 0.0)]), Some(vec![advised])),
        ];
        let table = summary_table(&suite(cases, None));
        assert_eq!(
            table,
            "CASE  WITH  W/OUT \u{394}      RUNS COST    NOTES\n\
             x     1.00  0.25  +0.75  2    $2.00   \n\
             y     0.00  0.00  0.00   2    $0.00   grader \"made\" cannot pass\n\
             \n\
             2 case(s) \u{b7} mean \u{394} +0.38 \u{b7} 12s \u{b7} $2.00"
        );
    }

    #[test]
    fn suite_outcome_sets_exit_codes_and_banners() {
        let mut hooked = run(1.0, 0.0);
        hooked.plugin_hook_approvals = Some(HookApprovals { approved: vec!["Bash".into()], refused: Vec::new() });
        let passing = suite(vec![case_report("a", ".", "case_yaml", vec![hooked], None, None)], None);
        let (code, notices) = suite_outcome(&passing, 0, 0, 1.0);
        assert_eq!(code, 0);
        assert_eq!(notices, vec!["\u{26a0} In 1 run, a plugin's permission hook approved calls that would not otherwise have run, so that run's result may depend on what the calls did. A warning under each of those runs names the tools, as does `pluginHookApprovals` under --json. Check that the hook is meant to approve them".to_string()]);
        assert_eq!(suite_outcome(&passing, 1, 0, 1.0).0, 1);
        assert_eq!(suite_outcome(&passing, 0, 0, 1.5).0, 1);
        let partial = suite(Vec::new(), Some(PartialReason::Interrupted));
        assert_eq!(suite_outcome(&partial, 0, 0, 1.0).0, 2);
        let errored = RunResult { ended_on_api_error: true, ..run(1.0, 0.0) };
        let api = suite(vec![case_report("a", ".", "case_yaml", vec![errored], None, None)], None);
        let (code, notices) = suite_outcome(&api, 0, 2, 0.0);
        assert_eq!(code, 1);
        assert!(notices[0].starts_with("\u{26a0} 2 runs could not be started by the harness"));
        assert!(notices[1].starts_with("\u{26a0} 1 run ended on an API error and scored 0 without grading"));
    }

    #[test]
    fn plugin_hook_lines_tally_tools() {
        let lines = plugin_hook_lines(&["Bash".into(), "Bash".into(), "Write".into()], &["Edit".into()]);
        assert_eq!(lines, vec![
            "A plugin's permission hook tried to allow 1 call that a deny rule blocks or that could not be checked against the deny rules, and the eval refused it: Edit".to_string(),
            "A plugin's permission hook approved 3 calls that would not otherwise have run: Bash \u{d7}2, Write".to_string(),
        ]);
    }

    fn sample_case(dir: &Path) -> Case {
        Case {
            schema_version: "1".into(),
            name: "demo".into(),
            description: None,
            tags: Vec::new(),
            plugins: None,
            context: Context::default(),
            execution: Execution {
                prompt: "do it".into(),
                max_turns: 10,
                timeout_seconds: 300,
                model: None,
                allowed_tools: Vec::new(),
                disallowed_tools: None,
                artifact_publish: None,
                growthbook_overrides: None,
                append_system_prompt: None,
                env: Vec::new(),
            },
            runs: 3,
            graders: vec![
                Grader {
                    name: "re".into(),
                    weight: 2.0,
                    arm: Some(GraderArm::WithOnly),
                    kind: GraderKind::Regex { target: Focus::Files, pattern: "x".into(), flags: String::new(), match_: RegexMatch::Count(0) },
                },
                Grader { name: "judge".into(), weight: 1.0, arm: None, kind: GraderKind::Llm { criteria: "ok?".into(), focus: Focus::LastMessage } },
            ],
            expected_outcome: None,
            case_file: dir.join("case.yaml"),
            case_dir: dir.to_path_buf(),
            case_source: CaseSource::CaseYaml,
            plugin_dirs: Vec::new(),
            plugin_dirs_under_test: Vec::new(),
            eval_dir_segments: Vec::new(),
        }
    }

    #[test]
    fn result_document_matches_the_reference_shape() {
        let case_ = sample_case(Path::new("/p/evals/demo"));
        let mut first = run(1.0, 0.5);
        first.graders = vec![verdict("re", true, 2.0, "found 0 matches (expected 0)")];
        first.duration_seconds = Some(3.0);
        let report = case_report("demo", "demo", "case_yaml", vec![first], None, None);
        let aggregate = suite(vec![report.clone()], None);
        let pairs = [(&case_, &report)];
        let inputs = ResultInputs {
            aggregate: &aggregate,
            resolved_cases: &pairs,
            root: "/p",
            ablation: "none",
            plugin_id: None,
            model_override: None,
            judge_model: None,
            case_filter: None,
            tag_filters: None,
            threshold: 1.0,
        };
        let mut err = Vec::new();
        let checked = check_result(&inputs, &mut err);
        assert!(checked.valid && err.is_empty());
        let text = result_json_text(&checked.result.to_value());
        let expected = r#"{
  "schemaVersion": 1,
  "claudeVersion": "2.1.337",
  "startedAt": "2026-12-08T10:00:00.000Z",
  "durationSeconds": 12,
  "costUsd": 0.5,
  "partial": false,
  "suite": {
    "root": "/p",
    "ablation": "none",
    "threshold": 1,
    "concurrency": 1,
    "plugins": []
  },
  "cases": [
    {
      "name": "demo",
      "dir": "demo",
      "source": "case_yaml",
      "promptMarkdown": "do it",
      "runsPerCase": 3,
      "timeoutSeconds": 300,
      "maxTurns": 10,
      "graders": [
        {
          "name": "re",
          "type": "regex",
          "weight": 2,
          "config": {
            "target": "files",
            "pattern": "x",
            "flags": "",
            "match": "count:0",
            "arm": "with-only"
          }
        },
        {
          "name": "judge",
          "type": "llm",
          "weight": 1,
          "graderMarkdown": "ok?",
          "config": {
            "criteria": "ok?",
            "focus": "last_message"
          }
        }
      ],
      "arms": {
        "with": [
          {
            "score": 1,
            "passed": true,
            "turns": 0,
            "costUsd": 0.5,
            "judgeCostUsd": 0,
            "durationSeconds": 3,
            "error": null,
            "tracePath": "/t/trace.jsonl",
            "skippedPaidGraders": false,
            "graders": [
              {
                "name": "re",
                "passed": true,
                "weight": 2,
                "explanation": "found 0 matches (expected 0)",
                "withOnly": false,
                "scored": true
              }
            ]
          }
        ]
      },
      "aggregates": {
        "score": 1,
        "passRate": 1
      }
    }
  ],
  "aggregates": {
    "casesTotal": 1,
    "casesPassed": 1,
    "overallScore": 1,
    "overallPassRate": 1
  }
}"#;
        assert_eq!(text, expected);
    }

    #[test]
    fn schema_drift_withholds_the_json() {
        let case_ = sample_case(Path::new("/p/evals/demo"));
        let report = case_report("demo", "demo", "case_yaml", vec![run(f64::NAN, 0.0)], None, None);
        let aggregate = suite(vec![report.clone()], None);
        let pairs = [(&case_, &report)];
        let inputs = ResultInputs {
            aggregate: &aggregate,
            resolved_cases: &pairs,
            root: "/p",
            ablation: "none",
            plugin_id: None,
            model_override: None,
            judge_model: None,
            case_filter: None,
            tag_filters: None,
            threshold: 1.0,
        };
        let mut err = Vec::new();
        let checked = check_result(&inputs, &mut err);
        assert!(!checked.valid);
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "warning: eval result doesn't match resultSchema.ts (cases.0.arms.with.0.score: Invalid input: expected number, received NaN) \u{2014} report this bug\n"
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert!(!emit_json(&JsonTarget::Stdout, &checked, None, Path::new("/"), &mut out, &mut err));
        assert!(out.is_empty());
        assert_eq!(String::from_utf8(err).unwrap(), "warning: --json result withheld because it failed schema validation\n");
    }

    #[test]
    fn json_file_output_creates_parents_and_overwrites() {
        let dir = scratch("json");
        let checked = CheckedResult { result: Js::Obj(vec![("a".into(), Js::Num(1.5))]), valid: true };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let target = JsonTarget::File("nested/out.json".into());
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested/out.json"), "old contents that are longer").unwrap();
        assert!(emit_json(&target, &checked, None, &dir, &mut out, &mut err));
        assert_eq!(std::fs::read_to_string(dir.join("nested/out.json")).unwrap(), "{\n  \"a\": 1.5\n}\n");
    }

    #[cfg(unix)]
    #[test]
    fn write_output_refuses_existing_and_linked_files() {
        let dir = scratch("write");
        let path = dir.join(AGGREGATE_FILE);
        write_output(&path, "one\n", true).unwrap();
        let again = write_output(&path, "two\n", true).unwrap_err();
        assert_eq!(again.message, "aggregate-result.json already exists; refusing to overwrite it");
        assert_eq!(again.telemetry.as_deref(), Some("output file: exists (exclusive create)"));
        crate::platform::symlink(&path, dir.join("link.json")).unwrap();
        let linked = write_output(&dir.join("link.json"), "x", false).unwrap_err();
        assert_eq!(linked.message, "link.json is a symlink (or its path loops through symlinks); use a regular file at a plain path");
        std::fs::hard_link(&path, dir.join("hard.json")).unwrap();
        let hard = write_output(&dir.join("hard.json"), "x", false).unwrap_err();
        assert_eq!(hard.message, "hard.json is hard-linked elsewhere (2 links); use a plain copy");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
    }

    #[test]
    fn results_directory_and_escaping() {
        assert_eq!(results_stamp("2026-12-08T10:00:00.123Z"), "2026-12-08T10-00-00-123Z");
        assert_eq!(results_segments(&["evals".into()], false, "2026-12-08T10:00:00.123Z"), ["evals", "results", "2026-12-08T10-00-00-123Z"]);
        assert_eq!(escape_invisible("a\u{2028}b\u{200b}c\u{e0001}"), "a\\u2028b\\u200bc\\udb40\\udc01");
    }
}
