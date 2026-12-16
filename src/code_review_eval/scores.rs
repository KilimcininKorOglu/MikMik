use std::collections::{BTreeMap, HashSet};

use super::format::{canonical, dedupe, money, plural, sha256_hex};
use super::schema::{Case, CaseRun, Config, JudgeInfo, Judged, Margin, Party, Review, RuleFile, RunResult, Score, Scores};

pub(crate) const SAMPLE_SIZE: usize = 40;
const Z: f64 = 1.96;
pub(crate) const SMALL_SAMPLE: usize = 6;
pub(crate) const RULES_UNREAD: &str = "rules left unread";
const RULE_BYTES: usize = 150_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Catch {
    Caught,
    NitOnly,
    Missed,
}

impl Catch {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Catch::Caught => "caught",
            Catch::NitOnly => "nit_only",
            Catch::Missed => "missed",
        }
    }
}

fn count<T>(items: impl IntoIterator<Item = T>, test: impl Fn(&T) -> bool) -> usize {
    items.into_iter().filter(|item| test(item)).count()
}

fn finished(run: &CaseRun, reps: usize) -> Option<usize> {
    let seen: Vec<usize> = run.reviews.iter().map(Review::rep).collect();
    let distinct = seen.iter().collect::<HashSet<_>>().len() == seen.len();
    (distinct && seen.iter().all(|rep| *rep >= 1 && *rep <= reps)).then(|| count(&run.reviews, |r| r.is_done()))
}

pub(crate) fn scored(run: &CaseRun, reps: usize) -> bool {
    finished(run, reps).is_some_and(|done| done * 2 > reps)
}

pub(crate) fn complete(run: &CaseRun, reps: usize) -> bool {
    run.reviews.len() == reps && finished(run, reps) == Some(reps)
}

pub(crate) fn important(judged: &Judged) -> bool {
    judged.finding.severity == "important"
}

pub(crate) fn unlabelled(judged: &Judged) -> bool {
    important(judged) && judged.judgement.label.is_none()
}

pub(crate) fn catches(run: &CaseRun, reps: usize) -> Vec<Option<Catch>> {
    run.case
        .expected_findings
        .iter()
        .enumerate()
        .map(|(index, expected)| {
            if expected.severity != "important" {
                return None;
            }
            let raised: Vec<Vec<&Judged>> = run
                .reviews
                .iter()
                .map(|review| review.findings().iter().filter(|f| f.judgement.matched_expected.contains(&index)).collect())
                .collect();
            if count(&raised, |found| found.iter().any(|f| important(f))) * 2 > reps {
                return Some(Catch::Caught);
            }
            Some(if count(&raised, |found| !found.is_empty()) * 2 > reps { Catch::NitOnly } else { Catch::Missed })
        })
        .collect()
}

fn done_reviews(run: &CaseRun) -> usize {
    count(&run.reviews, |r| r.is_done())
}

fn all_findings(run: &CaseRun) -> impl Iterator<Item = &Judged> {
    run.reviews.iter().flat_map(Review::findings)
}

fn per(total: usize, of: usize) -> Option<f64> {
    (of > 0).then(|| total as f64 / of as f64)
}

pub(crate) fn wilson(caught: usize, expected: usize) -> Margin {
    let (e, o) = (caught as f64, expected as f64);
    let s = e / o;
    let a = Z * Z / o;
    let l = (s + a / 2.0) / (1.0 + a);
    let c = Z * (s * (1.0 - s) / o + a / (4.0 * o)).sqrt() / (1.0 + a);
    Margin { low: if caught == 0 { 0.0 } else { (l - c).max(0.0) }, high: if caught == expected { 1.0 } else { (l + c).min(1.0) } }
}

pub(crate) fn score(cases: &[&CaseRun], reps: usize) -> Score {
    let scored_runs: Vec<&&CaseRun> = cases.iter().filter(|run| scored(run, reps)).collect();
    let all: Vec<Option<Catch>> = scored_runs.iter().flat_map(|run| catches(run, reps)).collect();
    let caught = count(&all, |c| **c == Some(Catch::Caught));
    let expected = count(&all, |c| c.is_some());
    let controls: Vec<&&&CaseRun> = scored_runs.iter().filter(|run| run.case.is_control()).collect();
    let control_findings: Vec<&Judged> = controls.iter().flat_map(|run| all_findings(run)).collect();
    let real = count(&control_findings, |f| f.judgement.label.as_deref() == Some("real"));
    let control_reviews: usize = controls.iter().map(|run| done_reviews(run)).sum();
    let comment_total: usize = scored_runs.iter().map(|run| all_findings(run).count()).sum();
    let comment_reviews: usize = scored_runs.iter().map(|run| done_reviews(run)).sum();
    Score {
        cases: cases.len(),
        unscored_cases: cases.iter().filter(|run| !scored(run, reps)).map(|run| run.case.name.clone()).collect(),
        caught,
        expected,
        nit_only: count(&all, |c| **c == Some(Catch::NitOnly)),
        margin: (expected > 0).then(|| wilson(caught, expected)),
        control_reviews,
        noise: per(control_findings.len() - real, control_reviews),
        real,
        important: count(&control_findings, |f| important(f) && f.judgement.label.as_deref() != Some("real")),
        not_worth_raising: count(&control_findings, |f| f.judgement.label.as_deref() == Some("not_worth_raising")),
        unlabelled_important: count(&control_findings, |f| unlabelled(f)),
        comments: per(comment_total, comment_reviews),
    }
}

pub(crate) fn scores(cases: &[CaseRun], reps: usize) -> Scores {
    let visible: Vec<&CaseRun> = cases.iter().filter(|run| !run.case.is_test()).collect();
    let test: Vec<&CaseRun> = cases.iter().filter(|run| run.case.is_test()).collect();
    Scores { visible: score(&visible, reps), test: (!test.is_empty()).then(|| score(&test, reps)) }
}

pub(crate) fn case_key(case: &Case) -> String {
    let findings: Vec<serde_json::Value> = case
        .expected_findings
        .iter()
        .map(|f| {
            serde_json::json!({"file": f.file, "line": f.line, "severity": f.severity, "summary": f.summary, "failure_scenario": f.failure_scenario})
        })
        .collect();
    canonical(&serde_json::json!([case.name, case.base, case.head, findings]))
}

pub(crate) fn run_name(now: chrono::DateTime<chrono::Utc>) -> String {
    format!("{}Z", now.format("%Y-%m-%dT%H-%M-%S"))
}

#[derive(Clone, Debug)]
pub(crate) struct RunHead {
    pub(crate) run: String,
    pub(crate) reviewer: Party,
    pub(crate) judge: JudgeInfo,
    pub(crate) config: Config,
    pub(crate) rules: Vec<RuleFile>,
    pub(crate) set_cases: usize,
}

pub(crate) fn result(head: &RunHead, partial: bool, stopped: Option<String>, cases: Vec<CaseRun>) -> RunResult {
    let mut keys: Vec<String> = cases.iter().map(|run| case_key(&run.case)).collect();
    keys.sort();
    let reviews: Vec<&Review> = cases.iter().flat_map(|run| &run.reviews).collect();
    RunResult {
        run: head.run.clone(),
        partial,
        stopped,
        reviewer: head.reviewer.clone(),
        judge: head.judge.clone(),
        reps: head.config.reps,
        level: head.config.level.clone(),
        max_findings: head.config.max_findings.clone(),
        review_md: head.rules.first().map(|rule| rule.text.clone()),
        review_md_files: head.rules.iter().skip(1).cloned().collect(),
        set_cases: head.set_cases,
        cases_sha256: sha256_hex(&keys.join("\n")),
        cost_usd: reviews.iter().map(|r| r.cost_usd()).sum(),
        reviews_without_cost: count(&reviews, |r| !r.cost_known()),
        scores: scores(&cases, head.config.reps),
        cases,
    }
}

pub(crate) fn last_whole(runs: &[RunResult]) -> Option<&RunResult> {
    runs.iter().rev().find(|run| !run.partial)
}

pub(crate) fn shown_run(runs: &[RunResult]) -> Option<&RunResult> {
    last_whole(runs).or(runs.last())
}

pub(crate) fn is_test(case: &Case, set: &[Case]) -> bool {
    case.is_test() || set.iter().any(|other| other.is_test() && (other.name == case.name || other.same_change(case)))
}

pub(crate) fn rules_unread(run: &RunResult) -> (Vec<String>, Vec<String>) {
    let rules: Vec<&super::schema::Rules> = run
        .cases
        .iter()
        .flat_map(|c| &c.reviews)
        .filter_map(|review| match review {
            Review::Done { rules: Some(rules), .. } => Some(rules),
            _ => None,
        })
        .collect();
    let files = run.review_md_files.iter().map(|f| f.path.clone()).filter(|path| rules.iter().any(|r| !r.read.contains(path))).collect();
    let mut warnings = dedupe(rules.iter().filter(|r| !r.warning.is_empty()).map(|r| r.warning.clone()));
    warnings.sort();
    (files, warnings)
}

fn settings(run: &RunResult) -> Vec<(&'static str, String)> {
    use serde_json::json;
    let (files, warnings) = rules_unread(run);
    let rule_files = |list: Vec<&RuleFile>| json!(list.iter().map(|f| json!({"path": f.path, "text": f.text})).collect::<Vec<_>>());
    let big = !warnings.is_empty() && run.review_md.as_deref().unwrap_or("").len() >= RULE_BYTES;
    vec![
        ("reviewer", json!([run.reviewer.name, run.reviewer.model])),
        ("judge", json!([run.judge.model, run.judge.effort])),
        ("Claude Code version", json!([run.reviewer.version, run.judge.version])),
        ("reps", json!(run.reps)),
        ("level", json!(run.level)),
        ("findings limit", run.max_findings.value()),
        ("cases", json!(run.cases_sha256)),
        ("REVIEW.md", json!([run.review_md, rule_files(run.review_md_files.iter().collect())])),
        (
            RULES_UNREAD,
            json!([
                warnings,
                rule_files(run.review_md_files.iter().filter(|f| files.contains(&f.path)).collect()),
                if big { json!(run.review_md) } else { json!(false) }
            ]),
        ),
    ]
    .into_iter()
    .map(|(key, value)| (key, canonical(&value)))
    .collect()
}

pub(crate) fn differences(a: &RunResult, b: &RunResult) -> Vec<String> {
    let before: BTreeMap<&str, String> = settings(a).into_iter().collect();
    let reviewed = [a, b].iter().all(|run| run.cases.iter().any(|c| !c.reviews.is_empty()));
    settings(b)
        .into_iter()
        .filter(|(key, value)| before.get(key) != Some(value))
        .map(|(key, _)| key.to_string())
        .filter(|key| reviewed || key != RULES_UNREAD)
        .collect()
}

pub(crate) fn baseline<'a>(runs: &'a [RunResult], run: &RunResult) -> Option<&'a RunResult> {
    let earlier: Vec<&RunResult> = runs.iter().filter(|r| !r.partial && r.run < run.run).collect();
    let same: Vec<&RunResult> = earlier.iter().copied().filter(|r| r.cases_sha256 == run.cases_sha256).collect();
    same.iter().rev().find(|r| !differences(r, run).is_empty()).copied().or(same.last().copied()).or(earlier.last().copied())
}

fn rule_lines(run: &RunResult) -> Vec<String> {
    dedupe(
        std::iter::once(run.review_md.clone().unwrap_or_default())
            .chain(run.review_md_files.iter().map(|f| f.text.clone()))
            .flat_map(|text| text.split('\n').map(|line| line.trim().to_string()).collect::<Vec<_>>())
            .filter(|line| !line.is_empty()),
    )
}

fn same_case(runs: &[&RunResult], case: &CaseRun) -> Vec<CaseRun> {
    let key = case_key(&case.case);
    runs.iter()
        .flat_map(|run| run.cases.iter().filter(|c| c.case.head == case.case.head && case_key(&c.case) == key && complete(c, run.reps)).cloned().collect::<Vec<_>>())
        .collect()
}

fn merged(runs: &[CaseRun]) -> CaseRun {
    let mut out = runs[0].clone();
    for run in &runs[1..] {
        out.case = run.case.clone();
        out.reviews.extend(run.reviews.iter().cloned());
    }
    out
}

#[derive(Clone, Debug)]
struct Shared {
    old: Vec<CaseRun>,
    now: Vec<CaseRun>,
    repeats: Vec<Vec<CaseRun>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Pair {
    pub(crate) before: f64,
    pub(crate) after: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AfterLabels {
    pub(crate) important: Pair,
    pub(crate) unlabelled: Pair,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Chance {
    pub(crate) caught: f64,
    pub(crate) raised: f64,
    pub(crate) noise: f64,
    pub(crate) important: f64,
    pub(crate) after_labels: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Side {
    pub(crate) shared_cases: usize,
    pub(crate) bugs: usize,
    pub(crate) caught: Pair,
    pub(crate) raised: Pair,
    pub(crate) tries: (usize, usize),
    pub(crate) noise: Option<Pair>,
    pub(crate) important: Option<Pair>,
    pub(crate) after_labels: Option<AfterLabels>,
    pub(crate) comments: Option<Pair>,
    pub(crate) chance: Option<Chance>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Bug {
    pub(crate) case: String,
    pub(crate) finding: usize,
    pub(crate) of: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Comparison {
    pub(crate) before: String,
    pub(crate) runs: (usize, usize),
    pub(crate) differences: Vec<String>,
    pub(crate) rule_lines: Vec<String>,
    pub(crate) partial_runs: Vec<String>,
    pub(crate) visible: Side,
    pub(crate) gained: Vec<Bug>,
    pub(crate) lost: Vec<Bug>,
    pub(crate) demoted: Vec<Bug>,
    pub(crate) dropped: Vec<Bug>,
    pub(crate) test: Option<Side>,
}

type Measure = fn(&CaseRun) -> Vec<f64>;

fn sum(values: impl IntoIterator<Item = f64>) -> f64 {
    values.into_iter().sum()
}

fn mean_of(entries: &[Shared], measure: impl Fn(&CaseRun) -> Vec<f64>) -> Pair {
    let side = |pick: fn(&Shared) -> &Vec<CaseRun>| {
        sum(entries.iter().map(|entry| {
            let runs = pick(entry);
            sum(runs.iter().flat_map(&measure)) / runs.len() as f64
        }))
    };
    Pair { before: side(|e| &e.old), after: side(|e| &e.now) }
}

fn per_case(entries: &[Shared], measure: Measure) -> Option<Pair> {
    let pair = mean_of(entries, measure);
    (!entries.is_empty()).then(|| Pair { before: pair.before / entries.len() as f64, after: pair.after / entries.len() as f64 })
}

fn spread(entries: &[Shared], measure: Measure) -> f64 {
    let parts = entries.iter().map(|entry| {
        let deviations: Vec<f64> = entry
            .repeats
            .iter()
            .flat_map(|runs| {
                let values: Vec<f64> = runs.iter().map(|run| sum(measure(run))).collect();
                let mean = sum(values.iter().copied()) / runs.len() as f64;
                values.into_iter().map(move |value| (value - mean).powi(2)).collect::<Vec<_>>()
            })
            .collect();
        let freedom = sum(entry.repeats.iter().map(|runs| (runs.len() as f64 - 1.0).max(0.0)));
        if freedom > 0.0 { sum(deviations) / freedom * (1.0 / entry.old.len() as f64 + 1.0 / entry.now.len() as f64) } else { 0.0 }
    });
    2.0 * sum(parts).sqrt()
}

fn spread_per_case(entries: &[Shared], measure: Measure, reps: usize) -> f64 {
    if entries.is_empty() { 0.0 } else { (1.0 / reps as f64).max(spread(entries, measure)) / entries.len() as f64 }
}

fn caught_measure(run: &CaseRun) -> Vec<f64> {
    catches(run, run.reviews.len()).into_iter().map(|c| f64::from(u8::from(c == Some(Catch::Caught)))).collect()
}

fn raised_counts(run: &CaseRun) -> Vec<f64> {
    run.case
        .expected_findings
        .iter()
        .enumerate()
        .map(|(index, expected)| {
            count(&run.reviews, |review| {
                expected.severity == "important" && review.is_done() && review.findings().iter().any(|f| f.judgement.matched_expected.contains(&index))
            }) as f64
        })
        .collect()
}

fn comments_measure(run: &CaseRun) -> Vec<f64> {
    vec![score(&[run], run.reviews.len()).comments.unwrap_or(0.0)]
}

fn important_measure(run: &CaseRun) -> Vec<f64> {
    vec![run.reviews.iter().flat_map(Review::findings).filter(|f| important(f)).count() as f64 / run.reviews.len() as f64]
}

fn noise_of(run: &CaseRun) -> Score {
    score(&[run], run.reviews.len())
}

fn side(entries: &[Shared], reps_before: usize, reps_after: usize) -> Side {
    let controls: Vec<Shared> = entries.iter().filter(|e| merged(&e.now).case.is_control()).cloned().collect();
    let bugs = entries.iter().flat_map(|e| merged(&e.now).case.expected_findings).filter(|f| f.severity == "important").count();
    let last_ones: Vec<Shared> = controls
        .iter()
        .map(|e| Shared { old: e.old[e.old.len() - 1..].to_vec(), now: e.now[e.now.len() - 1..].to_vec(), repeats: e.repeats.clone() })
        .collect();
    let real = mean_of(&last_ones, |run| vec![noise_of(run).real as f64]);
    let control_count = controls.len() as f64;
    let after_labels = (real.before + real.after > 0.0).then(|| AfterLabels {
        important: mean_of(&last_ones, |run| vec![noise_of(run).important as f64 / run.reviews.len() as f64 / control_count]),
        unlabelled: mean_of(&last_ones, |run| vec![noise_of(run).unlabelled_important as f64]),
    });
    let repeated = entries.iter().any(|e| e.repeats.iter().any(|runs| runs.len() > 1));
    Side {
        shared_cases: entries.len(),
        bugs,
        caught: mean_of(entries, caught_measure),
        raised: mean_of(entries, raised_counts),
        tries: (bugs * reps_before, bugs * reps_after),
        noise: per_case(&controls, comments_measure),
        important: per_case(&controls, important_measure),
        after_labels,
        comments: per_case(entries, comments_measure),
        chance: repeated.then(|| Chance {
            caught: (bugs as f64).min(spread(entries, caught_measure).max(1.0)),
            raised: ((bugs * reps_after) as f64).min(spread(entries, raised_counts).max(1.0)),
            noise: spread_per_case(&controls, comments_measure, reps_after),
            important: spread_per_case(&controls, important_measure, reps_after),
            after_labels: spread_per_case(&last_ones, important_measure, reps_after),
        }),
    }
}

const MEANS: usize = 3;

pub(crate) fn compare<'a>(before: &'a RunResult, now: &'a RunResult, set: &[Case], runs: &'a [RunResult]) -> Comparison {
    let differ = differences(before, now);
    let whole: Vec<&'a RunResult> = runs.iter().filter(|r| !r.partial && r.run <= now.run).collect();
    let group = |run: &'a RunResult, is_now: bool| -> Vec<&'a RunResult> {
        if run.partial || is_now && differ.is_empty() {
            return vec![run];
        }
        let alike: Vec<&'a RunResult> =
            whole.iter().copied().filter(|r| r.run != before.run && r.run != now.run && differences(r, run).is_empty()).collect();
        let keep = alike.len().saturating_sub(MEANS - 1);
        let mut out: Vec<&'a RunResult> = alike[keep..].to_vec();
        out.push(run);
        out
    };
    let olds = group(before, false);
    let nows = group(now, true);
    let mut repeats: Vec<(String, Vec<&RunResult>)> = Vec::new();
    for run in whole.iter().copied().filter(|r| [before, now].iter().any(|other| differences(r, other).iter().all(|d| d == "REVIEW.md"))) {
        let key = canonical(&serde_json::Value::Array(settings(run).into_iter().map(|(k, v)| serde_json::json!([k, v])).collect()));
        match repeats.iter_mut().find(|(held, _)| *held == key) {
            Some((_, list)) => list.push(run),
            None => repeats.push((key, vec![run])),
        }
    }
    let shared: Vec<(Shared, &CaseRun)> = now
        .cases
        .iter()
        .filter(|c| complete(c, now.reps) && !same_case(&[before], c).is_empty())
        .map(|c| (Shared { old: same_case(&olds, c), now: same_case(&nows, c), repeats: repeats.iter().map(|(_, list)| same_case(list, c)).collect() }, c))
        .collect();
    let visible: Vec<Shared> =
        shared.iter().filter(|(e, _)| e.old.iter().chain(&e.now).all(|run| !is_test(&run.case, set))).map(|(e, _)| e.clone()).collect();
    let test: Vec<Shared> = shared.iter().filter(|(e, _)| e.old.iter().chain(&e.now).all(|run| run.case.is_test())).map(|(e, _)| e.clone()).collect();
    struct Change {
        bug: Bug,
        was: Option<Catch>,
        is: Option<Catch>,
        dropped: bool,
    }
    let changes: Vec<Change> = visible
        .iter()
        .flat_map(|entry| {
            let (old, new) = (merged(&entry.old), merged(&entry.now));
            let now_catches = catches(&new, new.reviews.len());
            let (old_raised, new_raised) = (raised_counts(&old), raised_counts(&new));
            catches(&old, old.reviews.len())
                .into_iter()
                .enumerate()
                .map(|(index, was)| Change {
                    bug: Bug { case: new.case.name.clone(), finding: index, of: now_catches.len() },
                    was,
                    is: now_catches.get(index).copied().flatten(),
                    dropped: old_raised.get(index).is_some_and(|n| *n > 0.0) && new_raised.get(index).is_none_or(|n| *n == 0.0),
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let (old_lines, new_lines) = (rule_lines(before), rule_lines(now));
    let pick = |test: &dyn Fn(&Change) -> bool| changes.iter().filter(|c| test(c)).map(|c| c.bug.clone()).collect::<Vec<_>>();
    Comparison {
        before: before.run.clone(),
        runs: (olds.len(), nows.len()),
        differences: differ,
        rule_lines: new_lines
            .iter()
            .filter(|line| !old_lines.contains(line))
            .map(|line| format!("+ {line}"))
            .chain(old_lines.iter().filter(|line| !new_lines.contains(line)).map(|line| format!("- {line}")))
            .collect(),
        partial_runs: [before, now].iter().filter(|r| r.partial).map(|r| r.run.clone()).collect(),
        visible: side(&visible, before.reps, now.reps),
        gained: pick(&|c| c.was != Some(Catch::Caught) && c.is == Some(Catch::Caught)),
        lost: pick(&|c| c.was == Some(Catch::Caught) && c.is == Some(Catch::Missed)),
        demoted: pick(&|c| c.was == Some(Catch::Caught) && c.is == Some(Catch::NitOnly)),
        dropped: pick(&|c| c.dropped),
        test: (!test.is_empty()).then(|| side(&test, before.reps, now.reps)),
    }
}

pub(crate) fn compared(runs: &[RunResult], run: &RunResult, set: &[Case]) -> Option<Comparison> {
    let before = baseline(runs, run)?;
    (!run.partial).then(|| compare(before, run, set, runs))
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Size {
    pub(crate) bugs: usize,
    pub(crate) controls: usize,
    pub(crate) test_cases: usize,
    pub(crate) reps: usize,
    pub(crate) reviews: usize,
    pub(crate) text: String,
}

impl Size {
    pub(crate) fn of(cases: &[Case], reps: usize) -> Size {
        let reviews = cases.len() * reps;
        Size {
            bugs: count(cases, |c| !c.is_control()),
            controls: count(cases, |c| c.is_control()),
            test_cases: count(cases, |c| c.is_test()),
            reps,
            reviews,
            text: format!(
                "{reviews} {} ({} {}, {reps} {} each)",
                plural(reviews as f64, "review", "reviews"),
                cases.len(),
                plural(cases.len() as f64, "PR", "PRs"),
                plural(reps as f64, "run", "runs")
            ),
        }
    }

    pub(crate) fn value(&self) -> serde_json::Value {
        serde_json::json!({"bugs": self.bugs, "controls": self.controls, "test_cases": self.test_cases, "reps": self.reps, "reviews": self.reviews, "text": self.text})
    }

    pub(crate) fn kinds(&self) -> String {
        let tests = if self.test_cases > 0 {
            format!(", {} of them {}", self.test_cases, plural(self.test_cases as f64, "a test case", "test cases"))
        } else {
            String::new()
        };
        format!(
            "{} {} and {} {}{tests}",
            self.bugs,
            plural(self.bugs as f64, "bug PR", "bug PRs"),
            self.controls,
            plural(self.controls as f64, "healthy PR", "healthy PRs")
        )
    }
}

pub(crate) fn sample_size(cases: &[Case], reps: usize) -> Option<Size> {
    (cases.len() > SAMPLE_SIZE).then(|| Size::of(&sample(cases, SAMPLE_SIZE), reps))
}

pub(crate) fn sample(cases: &[Case], n: usize) -> Vec<Case> {
    let mut sorted: Vec<&Case> = cases.iter().collect();
    sorted.sort_by_cached_key(|c| sha256_hex(&format!("{}{}", c.base, c.head)));
    let controls: Vec<&Case> = sorted.iter().copied().filter(|c| c.is_control()).collect();
    let bug_take = n.div_ceil(2).max(n.saturating_sub(controls.len()));
    let bugs: Vec<&Case> = sorted.iter().copied().filter(|c| !c.is_control()).take(bug_take).collect();
    let control_take = n.saturating_sub(bugs.len());
    let chosen: Vec<&Case> = bugs.into_iter().chain(controls.into_iter().take(control_take)).collect();
    cases.iter().filter(|c| chosen.iter().any(|x| std::ptr::eq(*x, *c))).cloned().collect()
}

const TEST_DRAW: usize = 20;

pub(crate) fn draw_tests(cases: &[Case], random: &mut dyn FnMut() -> f64, reviewed: &HashSet<String>) -> Option<Vec<Case>> {
    let bugs: Vec<&Case> = cases.iter().filter(|c| !c.is_control()).collect();
    if bugs.len() < TEST_DRAW || cases.iter().any(Case::is_test) {
        return None;
    }
    let controls: Vec<&Case> = cases.iter().filter(|c| c.is_control()).collect();
    let mut drawn = draw(&bugs, random, reviewed);
    drawn.extend(draw(&controls, random, reviewed));
    Some(
        cases
            .iter()
            .map(|c| if drawn.contains(&c.name) { Case { split: Some("test".into()), ..c.clone() } } else { c.clone() })
            .collect(),
    )
}

fn draw(cases: &[&Case], random: &mut dyn FnMut() -> f64, reviewed: &HashSet<String>) -> Vec<String> {
    let mut fresh: Vec<String> = cases.iter().filter(|c| !reviewed.contains(&c.head)).map(|c| c.name.clone()).collect();
    let mut seen: Vec<String> = cases.iter().filter(|c| reviewed.contains(&c.head)).map(|c| c.name.clone()).collect();
    let want = super::format::js_round(cases.len() as f64 / 3.0) as usize;
    let mut out = Vec::new();
    while out.len() < want {
        let pool = if fresh.is_empty() { &mut seen } else { &mut fresh };
        if pool.is_empty() {
            break;
        }
        let at = (random() * pool.len() as f64).floor() as usize;
        out.push(pool.remove(at.min(pool.len() - 1)));
    }
    out
}

pub(crate) fn drawn_by_hash(case: &Case) -> bool {
    let hash = sha256_hex(&format!("{}{}", case.base, case.head));
    u64::from_str_radix(&hash[hash.len() - 8..], 16).unwrap_or(1) % 3 == 0
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Cost {
    pub(crate) low: f64,
    pub(crate) high: f64,
    pub(crate) lower_bound: bool,
}

pub(crate) const HIGH_COST: Cost = Cost { low: 0.5, high: 6.0, lower_bound: false };

pub(crate) fn review_cost(level: &str, model: &str, runs: &[RunResult]) -> Option<Cost> {
    if let Some(run) = runs.iter().rev().find(|r| r.level == level && r.reviewer.model == model && r.judge.model == model && r.cost_usd > 0.0) {
        let priced = run.cases.iter().flat_map(|c| &c.reviews).filter(|r| r.cost_usd() > 0.0).count();
        let each = run.cost_usd / priced as f64;
        return Some(Cost { low: each, high: each, lower_bound: run.reviews_without_cost > 0 });
    }
    (level == "high").then_some(HIGH_COST)
}

pub(crate) fn estimate(reviews: usize, cost: Cost) -> String {
    let n = reviews as f64;
    if cost.low == cost.high {
        format!("{} {}", if cost.lower_bound { "at least" } else { "about" }, money(cost.low * n))
    } else {
        format!("{} to {}", money(cost.low * n), money(cost.high * n))
    }
}

pub(crate) fn high_cost_note() -> String {
    format!("At level high a review costs about ${} to ${}, by the size of the change and the repo.", super::format::to_fixed(HIGH_COST.low, 2), super::format::js_number(HIGH_COST.high))
}

pub(crate) fn comment_id(run: &str, case: &str, rep: usize, at: usize) -> String {
    sha256_hex(&format!("{run}/{case}/{rep}/{at}"))[..8].to_string()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Extra {
    pub(crate) case: String,
    pub(crate) base: String,
    pub(crate) head: String,
    pub(crate) file: String,
    pub(crate) raised_in: usize,
    pub(crate) reviews: usize,
    pub(crate) comments: Vec<ExtraComment>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExtraComment {
    pub(crate) id: String,
    pub(crate) line: Option<f64>,
    pub(crate) summary: String,
    pub(crate) failure_scenario: String,
}

const NEAR: f64 = 5.0;

pub(crate) fn extras(run: &RunResult, set: &[Case]) -> Vec<Extra> {
    let mut out = Vec::new();
    for case_run in &run.cases {
        let case = &case_run.case;
        let Some(held) = set.iter().find(|c| c.same_change(case)) else { continue };
        if !held.is_control() || !case.is_control() || is_test(case, set) || !scored(case_run, run.reps) {
            continue;
        }
        struct Raised<'a> {
            judged: &'a Judged,
            rep: usize,
            at: usize,
        }
        let mut raised: Vec<Raised> = case_run
            .reviews
            .iter()
            .flat_map(|review| {
                review.findings().iter().enumerate().filter(|(_, f)| unlabelled(f)).map(move |(at, judged)| Raised { judged, rep: review.rep(), at })
            })
            .collect();
        raised.sort_by(|a, b| {
            crate::agent_import::locale_compare(&a.judged.finding.file, &b.judged.finding.file).then_with(|| {
                a.judged.finding.line.unwrap_or(0.0).partial_cmp(&b.judged.finding.line.unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal)
            })
        });
        let mut groups: Vec<Vec<Raised>> = Vec::new();
        for item in raised {
            match groups.last_mut() {
                Some(group)
                    if group.last().is_some_and(|last| {
                        last.judged.finding.file == item.judged.finding.file
                            && item.judged.finding.line.unwrap_or(0.0) - last.judged.finding.line.unwrap_or(0.0) <= NEAR
                    }) =>
                {
                    group.push(item)
                }
                _ => groups.push(vec![item]),
            }
        }
        for group in groups {
            out.push(Extra {
                case: case.name.clone(),
                base: case.base.clone(),
                head: case.head.clone(),
                file: group[0].judged.finding.file.clone(),
                raised_in: group.iter().map(|r| r.rep).collect::<HashSet<_>>().len(),
                reviews: done_reviews(case_run),
                comments: group
                    .iter()
                    .map(|r| ExtraComment {
                        id: comment_id(&run.run, &case.name, r.rep, r.at),
                        line: r.judged.finding.line,
                        summary: r.judged.finding.summary.clone(),
                        failure_scenario: r.judged.finding.failure_scenario.clone(),
                    })
                    .collect(),
            });
        }
    }
    out.sort_by(|a, b| b.raised_in.cmp(&a.raised_in));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_review_eval::schema::{Expected, Finding, Judgement};

    fn case(name: &str, findings: usize) -> Case {
        Case {
            name: name.into(),
            base: "a".repeat(40),
            head: format!("{:b<40}", name),
            expected_findings: (0..findings)
                .map(|i| Expected { file: format!("f{i}"), line: None, severity: "important".into(), summary: "s".into(), failure_scenario: String::new(), extra: Default::default() })
                .collect(),
            labels: None,
            source: None,
            split: None,
            extra: Default::default(),
        }
    }

    fn done(rep: usize, matched: &[(usize, &str)]) -> Review {
        Review::Done {
            rep,
            attempts: 1,
            model: "m".into(),
            rules: None,
            cost_usd: 1.0,
            cost_known: true,
            findings: matched
                .iter()
                .map(|(index, severity)| Judged {
                    finding: Finding { file: "f".into(), line: Some(1.0), severity: (*severity).into(), summary: "s".into(), failure_scenario: String::new(), fresh: false },
                    judgement: Judgement { matched_expected: vec![*index], label: None, reason: String::new() },
                })
                .collect(),
            missed: vec![],
            notes: vec![],
        }
    }

    #[test]
    fn a_bug_is_caught_when_most_reviews_raise_it_as_important() {
        let run = CaseRun { case: case("one", 2), reviews: vec![done(1, &[(0, "important"), (1, "nit")]), done(2, &[(0, "important"), (1, "nit")]), done(3, &[])] };
        assert!(scored(&run, 3));
        assert_eq!(catches(&run, 3), vec![Some(Catch::Caught), Some(Catch::NitOnly)]);
        let score = score(&[&run], 3);
        assert_eq!((score.caught, score.expected, score.nit_only), (1, 2, 1));
        assert_eq!(score.comments, Some(4.0 / 3.0));
    }

    #[test]
    fn wilson_interval_bounds() {
        let margin = wilson(0, 10);
        assert_eq!(margin.low, 0.0);
        assert!(margin.high > 0.0 && margin.high < 0.35);
        assert_eq!(wilson(10, 10).high, 1.0);
    }

    #[test]
    fn duplicate_reps_are_not_scored() {
        let run = CaseRun { case: case("one", 1), reviews: vec![done(1, &[]), done(1, &[])] };
        assert!(!scored(&run, 3));
    }
}
