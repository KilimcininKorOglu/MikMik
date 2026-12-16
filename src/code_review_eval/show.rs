use serde_json::{json, Value};

use super::format::{clip, indented, js_number, json_pretty, money, plural, row, tenth, to_fixed, vc, words};
use super::place::Place;
use super::schema::{Case, CaseRun, Judged, Review, RunResult, Score, CUT_OFF, FAILED_DIR, RESULTS_DIR};
use super::scores::{
    catches, complete, compare, compared, differences, estimate, extras, high_cost_note, is_test, last_whole, review_cost, rules_unread, sample,
    sample_size, scored, shown_run, Catch, Comparison, Extra, Pair, Size, RULES_UNREAD, SAMPLE_SIZE, SMALL_SAMPLE,
};
use super::{refused, Outcome};

fn findings_count(n: usize) -> String {
    format!("{n} {}", words(n, "finding"))
}

pub(crate) fn run_cost(run: &RunResult) -> String {
    if run.reviews_without_cost == 0 {
        return money(run.cost_usd);
    }
    if run.cost_usd > 0.0 { format!("at least {}", money(run.cost_usd)) } else { "unknown".into() }
}

fn unfinished(run: &RunResult) -> &'static str {
    if run.stopped.is_none() { "no case scored" } else { "not finished" }
}

fn important_expected<'a>(cases: impl Iterator<Item = &'a Case>) -> usize {
    cases.flat_map(|c| &c.expected_findings).filter(|f| f.severity == "important").count()
}

fn score_lines(run: &RunResult, score: &Score, note: &str, hint: bool) -> Vec<String> {
    let unscored = important_expected(run.cases.iter().filter(|c| score.unscored_cases.contains(&c.case.name)).map(|c| &c.case));
    let label_key = format!("important not labelled yet{}", if hint { ": see \"show --extras\", then \"label\"" } else { "" });
    let counts: Vec<String> = [
        ("marked real and not counted".to_string(), score.real),
        ("marked not worth raising".to_string(), score.not_worth_raising),
        (label_key, score.unlabelled_important),
    ]
    .into_iter()
    .filter(|(_, n)| *n > 0)
    .map(|(text, n)| format!("{n} {text}"))
    .collect();
    let mut lines = vec![
        row(
            "Recall",
            &if score.expected > 0 {
                format!(
                    "{} of {} caught{}{}",
                    score.caught,
                    findings_count(score.expected),
                    if score.nit_only > 0 { format!(" ({} more only as a nit)", score.nit_only) } else { String::new() },
                    if unscored > 0 { format!(", with {unscored} more not scored") } else { String::new() }
                )
            } else {
                "no findings were scored".into()
            },
        ),
        row(
            "Noise",
            &match score.noise {
                None => "no healthy PRs were scored".into(),
                Some(noise) => format!(
                    "{} comments per healthy PR, {} of them important{}",
                    to_fixed(noise, 1),
                    to_fixed(score.important as f64 / score.control_reviews as f64, 1),
                    if counts.is_empty() { String::new() } else { format!(" ({})", counts.join(", ")) }
                ),
            },
        ),
    ];
    if let Some(comments) = score.comments {
        lines.push(row("Comments", &format!("{} per review", to_fixed(comments, 1))));
    }
    if let Some(margin) = score.margin.as_ref().filter(|_| unscored == 0) {
        lines.push(row(
            "Margin",
            &format!(
                "recall could be {} to {} with {}{note}",
                super::format::percent(margin.low),
                super::format::percent(margin.high),
                findings_count(score.expected)
            ),
        ));
    }
    lines
}

fn size_note(run: &RunResult) -> &'static str {
    let n = important_expected(run.cases.iter().map(|c| &c.case));
    if n < 20 {
        ". About 20 findings is a good size to tune on"
    } else if n < 200 {
        ". About 200 findings is a good size for a rollout decision"
    } else {
        ""
    }
}

fn sentence(text: &str) -> String {
    if text.ends_with(['.', '!', '?']) { text.to_string() } else { format!("{text}.") }
}

pub(crate) fn summary(run: &RunResult, comparison: Option<&Comparison>, hint: bool) -> String {
    let visible = &run.scores.visible;
    let test = run.scores.test.as_ref();
    let reviews: Vec<&Review> = run.cases.iter().flat_map(|c| &c.reviews).collect();
    let noted = run
        .cases
        .iter()
        .filter(|c| !c.case.is_test())
        .flat_map(|c| &c.reviews)
        .filter(|r| matches!(r, Review::Done { notes, .. } if !notes.is_empty()))
        .count();
    let sampled = !run.partial && run.cases.len() < run.set_cases;
    let (files, warnings) = rules_unread(run);
    let left_out: Vec<String> = visible.unscored_cases.iter().chain(test.map(|t| &t.unscored_cases).into_iter().flatten()).cloned().collect();
    let finished_reviews = run.cases.iter().filter(|c| !left_out.contains(&c.case.name)).flat_map(|c| &c.reviews).filter(|r| r.is_done()).count();
    let failed = reviews.iter().filter(|r| matches!(r, Review::Failed { error, .. } if error != CUT_OFF)).count();
    let incomplete = run.cases.iter().filter(|c| !complete(c, run.reps)).count();
    let note = if run.partial || sampled { "" } else { size_note(run) };
    let mut lines = score_lines(run, visible, note, hint);
    lines.push(row("Cost", &format!("{} for {} {}", run_cost(run), reviews.len(), words(reviews.len(), "review"))));
    if sampled {
        lines.push(row("Sample", &format!("{} of {} cases", run.cases.len(), run.set_cases)));
    }
    if run.review_md.is_none() {
        lines.push(row("REVIEW.md", "none in this repo, so the reviews ran without one"));
    }
    for warning in &warnings {
        let files = if files.is_empty() { String::new() } else { format!("{}. ", files.join(", ")) };
        lines.push(row("Skipped", &vc(&format!("{files}/code-review says of REVIEW.md: {warning}"))));
    }
    let failed_place = format!("{RESULTS_DIR}/{}/{FAILED_DIR}", run.run);
    if failed > 0 && run.stopped.is_none() {
        lines.push(row(
            "Failed",
            &format!(
                "{failed} {}. A case still counts if more than half of its reviews finished, but a finding must still be raised in more than half of all its reviews, so recall can read low. Any output of failed tries is in the eval folder's {failed_place}, except for test cases",
                words(failed, "review")
            ),
        ));
    }
    if !left_out.is_empty() && run.stopped.is_none() {
        lines.push(row("Left out", &format!("{} {} where too few reviews finished: {}", left_out.len(), words(left_out.len(), "case"), left_out.join(", "))));
    }
    if noted > 0 {
        lines.push(row(
            "Notes",
            &format!(
                "{noted} {} notes. See them with \"claude code-review eval show --run {} <case>\"",
                plural(noted as f64, "review has", "reviews have"),
                run.run
            ),
        ));
    }
    if let Some(stopped) = &run.stopped {
        lines.push(row("Unfinished", &format!("{incomplete} {}", words(incomplete, "case"))));
        lines.push(row(
            "Stopped",
            &format!(
                "{} {}{}",
                sentence(&vc(stopped)),
                if finished_reviews == 0 {
                    "Too few reviews finished to score any case.".to_string()
                } else {
                    format!(
                        "The scores cover {finished_reviews} finished {}, from cases where more than half of their reviews finished.",
                        words(finished_reviews, "review")
                    )
                },
                if failed > 0 { format!(" Any output of failed tries is in the eval folder's {failed_place}, except for test cases.") } else { String::new() }
            ),
        ));
    }
    if let Some(test) = test {
        lines.push(String::new());
        lines.push(format!("Test cases, kept apart from tuning (totals over {} of {})", test.cases - test.unscored_cases.len(), test.cases));
        let mut quiet = test.clone();
        quiet.unlabelled_important = 0;
        lines.extend(score_lines(run, &quiet, "", hint));
    }
    lines.push(String::new());
    if let Some(comparison) = comparison {
        lines.push(comparison_text(comparison));
    }
    lines.join("\n")
}

fn chance_note(pair: Pair, chance: Option<f64>) -> &'static str {
    match chance {
        None => "",
        Some(limit) if (pair.after - pair.before).abs() > limit + 1e-9 => " (more than chance)",
        Some(_) => " (within chance)",
    }
}

fn caught_text(pair: Pair, bugs: usize) -> String {
    format!("{} of {} before, {} of {bugs} now", tenth(pair.before), findings_count(bugs), tenth(pair.after))
}

fn noise_text(pair: Pair, chance: Option<f64>) -> String {
    format!("{} comments per healthy PR before, {} now{}", to_fixed(pair.before, 2), to_fixed(pair.after, 2), chance_note(pair, chance))
}

fn bugs_text(bugs: &[super::scores::Bug]) -> String {
    bugs.iter().map(|b| if b.of == 1 { b.case.clone() } else { format!("{} (finding {})", b.case, b.finding + 1) }).collect::<Vec<_>>().join(", ")
}

pub(crate) fn comparison_text(c: &Comparison) -> String {
    let visible = &c.visible;
    let test = c.test.as_ref();
    let chance = visible.chance.as_ref();
    let unchanged = c.differences.iter().all(|d| d == "REVIEW.md");
    let (own, test_chance) = if unchanged { (chance, test.and_then(|t| t.chance.as_ref())) } else { (None, None) };
    let shown_rules: Vec<&String> = ["+", "-"].iter().flat_map(|sign| c.rule_lines.iter().filter(move |l| l.starts_with(sign)).take(4)).collect();
    let shared = visible.shared_cases + test.map_or(0, |t| t.shared_cases);
    if shared == 0 {
        return format!("Compared with {}: no case can be compared\n", c.before);
    }
    let (runs_before, runs_after) = c.runs;
    let mut lines = vec![format!(
        "Compared with {} on the {shared} {} that can be compared{}{}",
        c.before,
        words(shared, "case"),
        test.map_or(String::new(), |t| format!(" (test cases: {})", t.shared_cases)),
        if runs_before + runs_after > 2 { format!(", as means of {runs_before} {} before and {runs_after} now", words(runs_before, "run")) } else { String::new() }
    )];
    if !c.differences.is_empty() {
        lines.push(row("Differ in", &c.differences.join(", ")));
    }
    lines.extend(shown_rules.iter().map(|line| row("", &vc(&clip(line, 160)))));
    if c.rule_lines.len() > shown_rules.len() {
        lines.push(row("", &format!("and {} more", c.rule_lines.len() - shown_rules.len())));
    }
    if c.differences.iter().any(|d| d == RULES_UNREAD) {
        lines.push(row("Unreliable", "some rules were left unread, and not the same ones, which can move any figure below"));
    }
    if !c.partial_runs.is_empty() {
        lines.push(row(
            "Partial",
            &format!("{} {} only part of the set", c.partial_runs.join(" and "), plural(c.partial_runs.len() as f64, "covers", "cover")),
        ));
    }
    if visible.bugs > 0 {
        lines.push(row(
            "Caught",
            &format!(
                "{}{}{}",
                caught_text(visible.caught, visible.bugs),
                chance_note(visible.caught, own.map(|o| o.caught)),
                if chance.is_some_and(|a| visible.caught.before <= a.caught) { ". Too few to show harm: read the Raised line" } else { "" }
            ),
        ));
    }
    if !c.gained.is_empty() {
        lines.push(row("Gained", &bugs_text(&c.gained)));
    }
    if !c.lost.is_empty() {
        lines.push(row("Lost", &bugs_text(&c.lost)));
    }
    if !c.demoted.is_empty() {
        lines.push(row("Now a nit", &bugs_text(&c.demoted)));
    }
    if visible.bugs > 0 {
        lines.push(row(
            "Raised",
            &format!(
                "{} of {} times before, {} of {} now, at any severity{}{}",
                tenth(visible.raised.before),
                visible.tries.0,
                tenth(visible.raised.after),
                visible.tries.1,
                chance_note(visible.raised, own.map(|o| o.raised)),
                chance.map_or(String::new(), |a| format!(". Chance: up to {}", tenth(a.raised)))
            ),
        ));
    }
    if !c.dropped.is_empty() {
        lines.push(row("Dropped", &format!("no longer raised: {}", bugs_text(&c.dropped))));
    }
    if let Some(noise) = visible.noise {
        lines.push(row(
            "Noise",
            &format!("{}{}", noise_text(noise, own.map(|o| o.noise)), if visible.after_labels.is_some() { ". Labels not applied" } else { "" }),
        ));
    }
    if let Some(important) = visible.important {
        lines.push(row("Important", &noise_text(important, own.map(|o| o.important))));
    }
    if let Some(after) = &visible.after_labels {
        lines.push(row(
            "After labels",
            &format!(
                "{} important per healthy PR before ({} {} not labelled), {} now ({} not labelled), without those marked real{}{}",
                to_fixed(after.important.before, 2),
                tenth(after.unlabelled.before),
                plural(after.unlabelled.before, "comment", "comments"),
                to_fixed(after.important.after, 2),
                tenth(after.unlabelled.after),
                chance_note(after.important, own.map(|o| o.after_labels)),
                chance.map_or(String::new(), |a| format!(". Chance, with one run a side: up to {}", to_fixed(a.after_labels, 2)))
            ),
        ));
    }
    if let Some(comments) = visible.comments {
        lines.push(row("Comments", &format!("{} per review before, {} now", to_fixed(comments.before, 1), to_fixed(comments.after, 1))));
    }
    if visible.bugs > 0 || visible.noise.is_some() {
        lines.push(row(
            "Chance",
            &match chance {
                Some(a) => {
                    let mut parts = Vec::new();
                    if visible.bugs > 0 {
                        parts.push(format!("{} of {}", tenth(a.caught), findings_count(visible.bugs)));
                    }
                    if visible.noise.is_some() {
                        parts.push(format!("{} comments per healthy PR and {} important ones", to_fixed(a.noise, 2), to_fixed(a.important, 2)));
                    }
                    format!("up to {}, going by runs with nothing changed", parts.join(", "))
                }
                None => "not measured for these cases. Two runs with nothing changed measure it".into(),
            },
        ));
    }
    if let Some(test) = test.filter(|t| t.bugs > 0) {
        lines.push(row(
            "Test cases",
            &format!(
                "{}{}{}",
                caught_text(test.caught, test.bugs),
                chance_note(test.caught, test_chance.map(|o| o.caught)),
                test.chance.as_ref().map_or(String::new(), |tc| format!(
                    ". Chance: up to {} of {}{}",
                    tenth(tc.caught),
                    test.bugs,
                    if test.caught.before <= tc.caught { ". Too few to show harm" } else { "" }
                ))
            ),
        ));
    }
    if let Some(noise) = test.and_then(|t| t.noise) {
        lines.push(row("Test noise", &noise_text(noise, test_chance.map(|o| o.noise))));
    }
    lines.push(String::new());
    lines.join("\n")
}

pub(crate) fn history(runs: &[RunResult]) -> String {
    if runs.is_empty() {
        return "No runs yet.\n".into();
    }
    let head = ["Run", "Recall", "Test", "Noise", "Important", "Comments", "Cost", "Changed"];
    let mut table: Vec<Vec<String>> = vec![head.iter().map(|h| h.to_string()).collect()];
    for run in runs {
        let visible = &run.scores.visible;
        let before = runs.iter().rev().find(|r| !r.partial && r.run < run.run).unwrap_or(run);
        let changed_settings = differences(before, run);
        let left_out = run.cases.iter().filter(|c| !scored(c, run.reps)).count();
        let partly = run.cases.iter().filter(|c| scored(c, run.reps) && !complete(c, run.reps)).count();
        let recall = |score: Option<&Score>| match score {
            Some(s) if s.expected > 0 => format!("{} of {}", s.caught, s.expected),
            _ => "-".to_string(),
        };
        let mut changed = Vec::new();
        if run.partial {
            changed.push(unfinished(run).to_string());
        } else if left_out > 0 {
            changed.push(format!("{left_out} {} left out", words(left_out, "case")));
        }
        if !run.partial && partly > 0 {
            changed.push(format!("{partly} {} with reviews left out", words(partly, "case")));
        }
        if !run.partial && run.cases.len() < run.set_cases {
            changed.push(format!("sample of {}", run.cases.len()));
        }
        if !changed_settings.is_empty() {
            changed.push(changed_settings.join(", "));
        }
        if visible.real > 0 {
            changed.push(format!("{} marked real and not counted", visible.real));
        }
        table.push(vec![
            run.run.clone(),
            recall(Some(visible)),
            recall(run.scores.test.as_ref()),
            visible.noise.map_or("-".into(), |n| to_fixed(n, 1)),
            if visible.noise.is_none() { "-".into() } else { to_fixed(visible.important as f64 / visible.control_reviews as f64, 1) },
            visible.comments.map_or("-".into(), |n| to_fixed(n, 1)),
            run_cost(run),
            changed.join("; "),
        ]);
    }
    let widths: Vec<usize> = (0..head.len()).map(|i| table.iter().map(|r| super::format::js_len(&r[i])).max().unwrap_or(0)).collect();
    table
        .iter()
        .map(|cells| {
            let line: Vec<String> = cells.iter().enumerate().map(|(i, cell)| super::format::pad_end(cell, widths[i])).collect();
            format!("{}\n", line.join("  ").trim_end())
        })
        .collect()
}

fn place_text(file: &str, line: Option<f64>) -> String {
    format!("{}{}", vc(file), line.map_or(String::new(), |n| format!(":{}", js_number(n))))
}

fn finding_lines(judged: &Judged, index: usize) -> Vec<String> {
    let f = &judged.finding;
    let j = &judged.judgement;
    let raises = if j.matched_expected.is_empty() {
        "Raises no expected finding".to_string()
    } else {
        format!(
            "Raises expected {} {}",
            words(j.matched_expected.len(), "finding"),
            j.matched_expected.iter().map(|g| (g + 1).to_string()).collect::<Vec<_>>().join(", ")
        )
    };
    let mut lines = vec![format!(
        "  {}. {}, {}. {raises}.{}",
        index + 1,
        f.severity,
        place_text(&f.file, f.line),
        j.label.as_ref().map_or(String::new(), |l| format!(" Marked {}.", l.replace('_', " ")))
    )];
    lines.extend(indented("     ", &f.summary));
    lines.extend(indented("     ", &f.failure_scenario));
    lines.extend(indented("     ", &if j.reason.is_empty() { String::new() } else { format!("Judge: {}", j.reason) }));
    lines
}

fn review_lines(review: &Review) -> Vec<String> {
    match review {
        Review::Failed { rep, attempts, error, .. } => {
            let mut lines = vec![format!("Review {rep}: failed after {attempts} {}", plural(*attempts as f64, "try", "tries"))];
            lines.extend(indented("  ", error));
            lines
        }
        Review::Done { rep, findings, missed, notes, .. } => {
            let mut lines = vec![format!("Review {rep}: {} {}", findings.len(), words(findings.len(), "comment"))];
            lines.extend(findings.iter().enumerate().flat_map(|(i, f)| finding_lines(f, i)));
            lines.extend(missed.iter().flat_map(|m| indented("  ", &format!("Missed expected finding {}: {}", m.expected + 1, m.why))));
            lines.extend(notes.iter().flat_map(|n| indented("  ", &format!("Note: {n}"))));
            lines
        }
    }
}

fn case_detail(run: &CaseRun, reps: usize) -> String {
    let case = &run.case;
    let finished: Vec<&[Judged]> = run.reviews.iter().filter(|r| r.is_done()).map(Review::findings).collect();
    let is_scored = scored(run, reps);
    let states = catches(run, reps);
    let need = reps / 2 + 1;
    let mut lines = vec![
        format!("{}: {}", case.name, if case.is_control() { "a healthy PR, with no known bug" } else { "a bug PR" }),
        format!("Base    {}", case.base),
        format!("Head    {}", case.head),
    ];
    if let Some(source) = &case.source {
        lines.push(format!("Source  {}", vc(source)));
    }
    if !is_scored {
        lines.push(format!("Not scored: it needs {need} finished {} of {reps}, and has {}.", words(need, "review"), finished.len()));
    }
    lines.push(String::new());
    for (index, expected) in case.expected_findings.iter().enumerate() {
        let raised: Vec<Vec<&Judged>> =
            finished.iter().map(|findings| findings.iter().filter(|f| f.judgement.matched_expected.contains(&index)).collect()).collect();
        let state = states.get(index).copied().flatten();
        let verdict = if is_scored {
            state.map(|s| match s {
                Catch::Caught => "caught",
                Catch::NitOnly => "caught only as a nit",
                Catch::Missed => "missed",
            })
        } else {
            Some("not scored")
        };
        lines.push(format!(
            "Expected finding {}, {}, {}: {}",
            index + 1,
            expected.severity,
            place_text(&expected.file, expected.line.map(|n| n as f64)),
            verdict.unwrap_or("not counted, because it is not important")
        ));
        lines.extend(indented("  ", &expected.summary));
        lines.extend(indented("  ", &expected.failure_scenario));
        lines.push(format!(
            "  Raised in {} of {} {}{}, as important in {}.{}",
            raised.iter().filter(|r| !r.is_empty()).count(),
            finished.len(),
            if finished.len() == reps { "" } else { "finished " },
            words(finished.len(), "review"),
            raised.iter().filter(|r| r.iter().any(|f| super::scores::important(f))).count(),
            if is_scored && state.is_some() { format!(" To count as caught, it must be raised as important in {need} of {reps}.") } else { String::new() }
        ));
    }
    if !case.expected_findings.is_empty() {
        lines.push(String::new());
    }
    lines.extend(run.reviews.iter().flat_map(review_lines));
    lines.push(String::new());
    lines.join("\n")
}

pub(crate) fn extras_text(extras: &[Extra]) -> String {
    extras
        .iter()
        .flat_map(|e| {
            let mut lines = vec![format!("{} at {}, raised in {} of {} {}", e.case, e.head, e.raised_in, e.reviews, words(e.reviews, "review"))];
            for c in &e.comments {
                lines.push(format!("  {}  {}", c.id, place_text(&e.file, c.line)));
                lines.extend(indented("            ", &clip(&c.summary, 300)));
            }
            lines.push(String::new());
            lines
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn json_view(set: &[Case], reps: usize, runs: &[RunResult], unreadable: &[String]) -> Value {
    let shown = shown_run(runs);
    let cases: Vec<Value> = set
        .iter()
        .filter(|c| !c.is_test())
        .map(|c| {
            json!({
                "name": c.name,
                "kind": if c.is_control() { "control" } else { "bug" },
                "source": c.source,
                "expected_findings": c.expected_findings.iter().map(|f| json!({"file": f.file, "summary": f.summary})).collect::<Vec<_>>(),
            })
        })
        .collect();
    let last_run = shown.map_or(Value::Null, |l| {
        let bugs: Vec<Value> = l
            .cases
            .iter()
            .filter(|c| !is_test(&c.case, set) && scored(c, l.reps))
            .flat_map(|c| {
                catches(c, l.reps).into_iter().enumerate().filter_map(|(m, state)| state.map(|s| json!({"case": c.case.name, "finding": m, "state": s.text()})))
            })
            .collect();
        json!({
            "run": l.run,
            "partial": l.partial,
            "stopped": l.stopped,
            "reviewer": l.reviewer.name,
            "level": l.level,
            "max_findings": l.max_findings.value(),
            "reps": l.reps,
            "cases": l.cases.len(),
            "set_cases": l.set_cases,
            "has_review_md": l.review_md.is_some(),
            "cost_usd": super::format::num(l.cost_usd),
            "reviews_without_cost": l.reviews_without_cost,
            "scores": {"visible": l.scores.visible.value(), "test": l.scores.test.as_ref().map_or(Value::Null, Score::value)},
            "bugs": bugs,
        })
    });
    let later = match (shown, runs.last()) {
        (Some(s), Some(last)) if !std::ptr::eq(s, last) => Value::from(last.run.clone()),
        (None, Some(last)) => Value::from(last.run.clone()),
        _ => Value::Null,
    };
    json!({
        "set": Size::of(set, reps).value(),
        "sample": sample_size(set, reps).map_or(Value::Null, |s| s.value()),
        "cases": cases,
        "last_run": last_run,
        "later_run": later,
        "unreadable_runs": unreadable,
    })
}

fn test_case_refusal(name: &str) -> Outcome {
    refused(
        "test_case",
        &format!(
            "{name} is a test case. Its results stay hidden, so that the test cases remain a fair check of the tuning. Their totals are in \"claude code-review eval show\"."
        ),
    )
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ShowOptions {
    pub(crate) compare: bool,
    pub(crate) history: bool,
    pub(crate) extras: bool,
    pub(crate) limit: Option<String>,
    pub(crate) run: Option<String>,
    pub(crate) json: bool,
}

pub(crate) struct ShowEnv<'a> {
    pub(crate) version: &'a str,
    pub(crate) cost_limit: f64,
    pub(crate) in_sandbox: bool,
}

pub(crate) fn show(place: &Place, names: &[String], opts: &ShowOptions, env: &ShowEnv<'_>) -> Outcome {
    let ShowOptions { compare: comparing, history: listing, extras: wants_extras, limit, run: chosen, json: as_json } = opts;
    if limit.is_some() && (!*wants_extras || !limit.as_deref().is_some_and(positive_whole)) {
        return refused("bad_usage", "--limit goes with --extras, and takes a whole number above 0.");
    }
    let asks = [*comparing, *listing, *wants_extras].iter().filter(|f| **f).count();
    let any = *comparing || *listing || *wants_extras;
    if asks > 1
        || any && chosen.is_some()
        || (*listing || *wants_extras) && !names.is_empty()
        || !*comparing && names.len() > 1
        || *as_json && (any || !names.is_empty())
    {
        return refused(
            "bad_usage",
            "Ask for one thing at a time: one case, --compare with two runs or none, --history, or --extras. Use --run with a case, or alone. Use --json alone or with --run.",
        );
    }
    let set = match super::load_set(place) {
        Ok(set) => set,
        Err(outcome) => {
            if *as_json && chosen.is_none() && matches!(&outcome, Outcome::Refused { code, .. } if *code == "no_set") {
                return Outcome::Done(format!("{}\n", json_pretty(&json!({"set": null}))));
            }
            return outcome;
        }
    };
    let cases = &set.cases;
    let (runs, unreadable) = super::store::runs(&place.eval_dir);
    let unreadable_names: Vec<String> = unreadable.iter().map(|u| u.run.clone()).collect();
    let unread_note = if unreadable_names.is_empty() {
        String::new()
    } else {
        format!(
            "Could not read {} {}: {}. \"claude code-review eval show --history\" says why.\n",
            unreadable_names.len(),
            words(unreadable_names.len(), "run"),
            unreadable_names.join(", ")
        )
    };
    let named_runs: Vec<&String> = if *comparing { names.iter().collect() } else { Vec::new() };
    let missing = named_runs.into_iter().chain(chosen.iter()).find(|name| !runs.iter().any(|r| &r.run == *name)).cloned();
    if *listing {
        let rest = if unreadable.is_empty() {
            String::new()
        } else {
            format!("\nNot listed:\n{}\n", unreadable.iter().map(|u| u.error.clone()).collect::<Vec<_>>().join("\n"))
        };
        return Outcome::Done(format!("{}{rest}", history(&runs)));
    }
    if *comparing && !names.is_empty() && names.len() != 2 {
        return refused("bad_usage", "--compare takes two runs, or none for the last two whole runs.");
    }
    if let Some(name) = missing {
        if let Some(bad) = unreadable.iter().find(|u| u.run == name) {
            return refused("unreadable_run", &format!("Run {name} is there, but its result can't be read.\n{}", bad.error));
        }
        let listed = if runs.is_empty() {
            "No runs have been saved yet.".to_string()
        } else {
            format!("The runs are: {}.", runs.iter().map(|r| r.run.clone()).collect::<Vec<_>>().join(", "))
        };
        return refused("no_such_run", &format!("There is no run {name}. {listed}"));
    }
    if *comparing {
        let whole: Vec<RunResult> = runs.iter().filter(|r| !r.partial).cloned().collect();
        let pair: Option<(RunResult, RunResult)> = if names.is_empty() {
            whole.last().and_then(|last| super::scores::baseline(&whole, last).map(|before| (before.clone(), last.clone())))
        } else {
            let picked: Vec<&RunResult> = runs.iter().filter(|r| names.contains(&r.run)).collect();
            match picked.as_slice() {
                [a, b] => Some(((*a).clone(), (*b).clone())),
                _ => None,
            }
        };
        let Some((before, now)) = pair else {
            return if names.is_empty() {
                let note = if unread_note.is_empty() { String::new() } else { format!("\n{}", unread_note.trim_end()) };
                refused(
                    "no_runs",
                    &format!(
                        "A comparison needs two whole runs, and there {} {}.{note}",
                        plural(whole.len() as f64, "is", "are"),
                        whole.len()
                    ),
                )
            } else {
                refused("bad_usage", "--compare takes two different runs.")
            };
        };
        return Outcome::Done(format!("Run {}\n{}{unread_note}", now.run, comparison_text(&compare(&before, &now, cases, &runs))));
    }
    let picked: Option<&RunResult> = if *wants_extras {
        last_whole(&runs)
    } else {
        match chosen {
            None => shown_run(&runs),
            Some(name) => runs.iter().find(|r| &r.run == name),
        }
    };
    let first = names.first();
    if let Some(name) = first {
        if cases.iter().any(|c| &c.name == name && c.is_test()) {
            return test_case_refusal(name);
        }
    }
    if first.is_some() || *wants_extras {
        let Some(run) = picked else {
            return refused(
                "no_runs",
                &if unread_note.is_empty() {
                    format!("No {} yet. Start one with \"claude code-review eval run\".", if *wants_extras { "whole run" } else { "runs" })
                } else {
                    format!("No run can be shown.\n{}", unread_note.trim_end())
                },
            );
        };
        let Some(name) = first else {
            let all = extras(run, cases);
            let take = limit.as_deref().map_or(10, |l| l.parse::<usize>().unwrap_or(10));
            let shown: Vec<Extra> = all.iter().take(take).cloned().collect();
            let more = all.len() - shown.len();
            return Outcome::Done(format!(
                "Run {}. Important comments only: \"show <case>\" has the minor ones.\n{}{}{unread_note}",
                run.run,
                if all.is_empty() { "No important comment on a healthy PR waits for a label.\n".to_string() } else { extras_text(&shown) },
                if more > 0 { format!("{more} more {}. Label these first, or use --limit.\n", words(more, "place")) } else { String::new() }
            ));
        };
        let Some(case_run) = run.cases.iter().find(|c| &c.case.name == name) else {
            return refused(
                "no_such_case",
                &format!(
                    "Run {} has no case {name}. It may be newer than that run, or outside its sample. \"show --history\" lists the runs, and --run picks one.",
                    run.run
                ),
            );
        };
        if is_test(&case_run.case, cases) {
            return test_case_refusal(name);
        }
        return Outcome::Done(format!("Run {}\n{}{unread_note}", run.run, case_detail(case_run, run.reps)));
    }
    if *as_json {
        let view = match (chosen, picked) {
            (Some(_), Some(run)) => {
                let mut visible = run.clone();
                visible.cases.retain(|c| !is_test(&c.case, cases));
                visible.value()
            }
            _ => json_view(cases, set.config.reps, &runs, &unreadable_names),
        };
        return Outcome::Done(format!("{}\n", json_pretty(&view)));
    }
    let reps = set.config.reps;
    let size = Size::of(cases, reps);
    let big = sample_size(cases, reps);
    let whole = last_whole(&runs);
    let small = (whole.is_none() && cases.len() > SMALL_SAMPLE).then(|| Size::of(&sample(cases, SMALL_SAMPLE), reps));
    let model = super::eval_model(None);
    let cost = review_cost(&set.config.level, &model, &runs);
    let priced = |size: &Size| match cost {
        Some(cost) if size.reviews > 0 => format!("{}: {}", size.text, estimate(size.reviews, cost)),
        _ => size.text.clone(),
    };
    let at_once = size.reviews.div_ceil(super::run::AT_ONCE);
    let latest = runs.last();
    let rules = super::rules::review_md_files(&place.repo_dir).ok();
    let level = &set.config.level;
    let mut lines = vec![
        format!(
            "The set has {}.{} One run takes {}.{}{}",
            size.kinds(),
            if size.bugs.abs_diff(size.controls) * 4 > cases.len() { " About as many of each works best." } else { "" },
            priced(&size),
            big.as_ref().map_or(String::new(), |b| format!(" With --sample {SAMPLE_SIZE} it takes {}.", priced(b))),
            small.as_ref().map_or(String::new(), |s| format!(" To start small, --sample {SMALL_SAMPLE} takes {}.", priced(s)))
        ),
        format!(
            "{} Cost limit: {} a run (run --max-cost changes it). A run doesn't start if even its lowest estimate is above it, and past it asks whether to go on, or stops.",
            match cost {
                Some(cost) if cost.low == cost.high => format!(
                    "Cost per review in the last run at level {level}: {}{}.",
                    if cost.lower_bound { "at least " } else { "" },
                    money(cost.low)
                ),
                _ => format!(
                    "{}{}",
                    high_cost_note(),
                    if level == "high" { String::new() } else { format!(" No run has shown the cost at level {level} yet.") }
                ),
            },
            money(env.cost_limit)
        ),
        format!("Reviews and the judge run on {model}. {}", super::price_note(&model)),
    ];
    if at_once > 0 {
        lines.push(format!("{} reviews run at once: allow {at_once} to {} minutes.", super::run::AT_ONCE, at_once * 4));
    }
    if env.in_sandbox {
        lines.push("Reviews can't run inside Claude Code's sandbox. Start them with ! in Claude Code, or from a terminal in this repo.".into());
    }
    if let Some(whole) = whole {
        if whole.reviewer.version != env.version {
            lines.push("Claude Code has changed since the last whole run, so a new run set against it can't show what REVIEW.md does.".into());
        }
        if let Some(rules) = &rules {
            let now = super::format::canonical(&json!([
                rules.first().map(|r| r.text.clone()),
                rules.iter().skip(1).map(|r| json!({"path": r.path, "text": r.text})).collect::<Vec<_>>()
            ]));
            let then = super::format::canonical(&json!([
                whole.review_md,
                whole.review_md_files.iter().map(|r| json!({"path": r.path, "text": r.text})).collect::<Vec<_>>()
            ]));
            if now != then {
                lines.push("REVIEW.md has changed since the last whole run.".into());
            }
        }
    }
    lines.extend(super::rules::folder_review_md_note(&place.repo_dir));
    lines.extend(set.notes.iter().cloned());
    lines.push(String::new());
    if let (None, Some(latest), Some(shown)) = (chosen, latest, picked) {
        if !std::ptr::eq(latest, shown) {
            lines.push(format!("A later run is partial ({}). To see it: show --run {}", unfinished(latest), latest.run));
        }
    }
    match picked {
        Some(run) => {
            lines.push(format!(
                "Run {}{}: {} of {} {} scored",
                run.run,
                if run.partial { format!(" ({})", unfinished(run)) } else { String::new() },
                run.cases.iter().filter(|c| scored(c, run.reps)).count(),
                run.cases.len(),
                words(run.cases.len(), "case")
            ));
            lines.push(summary(run, compared(&runs, run, cases).as_ref(), whole.is_some_and(|w| std::ptr::eq(w, run))));
        }
        None => lines.push(if unread_note.is_empty() { "No runs yet.\n".into() } else { "No run can be shown.\n".into() }),
    }
    Outcome::Done(lines.join("\n") + &unread_note)
}

pub(crate) fn positive_whole(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| ('1'..='9').contains(&c)) && chars.all(|c| c.is_ascii_digit())
}
