use std::collections::{HashMap, HashSet};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use super::checkout::{Checkout, CheckoutRequest};
use super::child::{ChildOutput, ChildRequest, ChildRunner, ClaudeChild, Confinement, Next, ReviewFailure, Thrown};
use super::cli::Opts;
use super::format::{count, js_round, money, plural, vc, words};
use super::judge::{JudgeRequest, Verdict};
use super::place::{FsError, Place};
use super::reviewer::{ReviewRequest, Reviewed};
use super::schema::{Case, CaseRun, Config, JudgeInfo, Party, Review, RuleFile, CASES_FILE, CUT_OFF, FAILED_DIR, RESULTS_DIR};
use super::scores::{baseline, complete, compared, differences, estimate, last_whole, result, review_cost, run_name, sample, scored, RunHead, Size, HIGH_COST, SMALL_SAMPLE};
use super::signal::{Clock, Controller, Signal, WallClock};
use super::{refused, Fault, Gate, Outcome};

pub(crate) const AT_ONCE: usize = 4;
const IN_A_ROW: usize = 3;
const JUDGE_EFFORT: &str = "medium";

pub(crate) struct Plan {
    pub(crate) model: String,
    pub(crate) repo_dir: PathBuf,
    pub(crate) eval_dir: PathBuf,
    pub(crate) cases: Vec<Case>,
    pub(crate) config: Config,
    pub(crate) rules: Vec<RuleFile>,
    pub(crate) tmp_root: PathBuf,
    pub(crate) signal: Signal,
    pub(crate) judge_signal: Signal,
    pub(crate) result_dir: Option<PathBuf>,
    pub(crate) cost_limit_usd: f64,
    pub(crate) unknown_review_usd: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Spent {
    pub(crate) spent_usd: f64,
    pub(crate) is_known: bool,
    pub(crate) limit_usd: f64,
}

pub(crate) struct Progress<'a> {
    pub(crate) status: &'static str,
    pub(crate) finished: usize,
    pub(crate) total: usize,
    pub(crate) cases: &'a [CaseRun],
}

type Prepare<'a> = &'a (dyn Fn(&CheckoutRequest<'_>) -> Result<Checkout, Fault> + Sync);

pub(crate) struct Deps<'a> {
    pub(crate) prepare: Prepare<'a>,
    pub(crate) child: &'a dyn ChildRunner,
    pub(crate) clock: &'a dyn Clock,
    pub(crate) ask: Option<&'a (dyn Fn(&Spent, &Signal) -> bool + Sync)>,
    pub(crate) on_progress: &'a (dyn Fn(Progress<'_>) + Sync),
}

#[derive(Clone, Debug)]
pub(crate) struct Evaluated {
    pub(crate) cases: Vec<CaseRun>,
    pub(crate) unscored: Vec<(String, String)>,
    pub(crate) stopped: Option<String>,
    pub(crate) at_cost_limit: bool,
}

struct Ended {
    case: usize,
    record: Review,
    counted_usd: f64,
}

#[derive(Default)]
struct State {
    stopped: Option<String>,
    at_cost_limit: bool,
    limit_usd: f64,
    failed_cases: HashMap<String, String>,
    failed_in_a_row: HashSet<String>,
    failures: HashMap<String, usize>,
    waiting: Vec<usize>,
    ended: Vec<Ended>,
}

struct Engine<'a> {
    plan: &'a Plan,
    deps: &'a Deps<'a>,
    stop: Controller,
    signal: Signal,
    state: Mutex<State>,
    asking: Mutex<()>,
}

struct Tally {
    retries: usize,
    cost_usd: f64,
    cost_known: bool,
    unreported: usize,
    tries: Vec<String>,
    judging: bool,
}

impl Tally {
    fn add(&mut self, cost: Option<f64>, unpriced: bool) {
        self.cost_usd += cost.unwrap_or(0.0);
        self.cost_known &= cost.is_some() && !unpriced;
        self.unreported += usize::from(cost.is_none());
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn give_up(message: &str) -> Thrown {
    Thrown::Review(ReviewFailure::new(message, Some(0.0), Next::GiveUp))
}

impl Engine<'_> {
    fn too_many_failed(&self, state: &State, case: usize) -> bool {
        let reps = self.plan.config.reps;
        let failed = state.failures.get(&self.plan.cases[case].name).copied().unwrap_or(0);
        reps.saturating_sub(failed) * 2 <= reps
    }

    fn check_failures(&self, case: usize) -> Result<(), Thrown> {
        if self.too_many_failed(&lock(&self.state), case) {
            return Err(give_up("Too many of this case's reviews failed, so this one wasn't finished."));
        }
        Ok(())
    }

    fn case_runs(&self, state: &State) -> Vec<CaseRun> {
        self.plan
            .cases
            .iter()
            .enumerate()
            .map(|(index, case)| {
                let mut reviews: Vec<Review> = state.ended.iter().filter(|e| e.case == index).map(|e| e.record.clone()).collect();
                reviews.sort_by_key(Review::rep);
                CaseRun { case: case.clone(), reviews }
            })
            .collect()
    }

    fn stop_at_limit(&self, state: &mut State) {
        if state.stopped.is_some() || self.signal.aborted() {
            return;
        }
        let limit = state.limit_usd;
        let spent: f64 = state.ended.iter().map(|e| e.record.cost_usd()).sum();
        state.stopped = Some(if spent > limit {
            format!("The run's reviews cost more than its limit of {}, so it started no more.", money(limit))
        } else {
            format!(
                "The run's reviews may have cost more than its limit of {}, counting each try that reported no cost as {}, so it started no more.",
                money(limit),
                money(self.plan.unknown_review_usd)
            )
        });
        state.at_cost_limit = true;
    }

    fn past_limit(&self) -> bool {
        let over = |state: &State| -> Option<Spent> {
            let spent: f64 = state.ended.iter().map(|e| e.counted_usd).sum();
            let known: f64 = state.ended.iter().map(|e| e.record.cost_usd()).sum();
            (spent > state.limit_usd && !state.at_cost_limit && !self.signal.aborted())
                .then_some(Spent { spent_usd: spent, is_known: known >= spent, limit_usd: state.limit_usd })
        };
        loop {
            if over(&lock(&self.state)).is_none() {
                break;
            }
            let Some(ask) = self.deps.ask else {
                self.stop_at_limit(&mut lock(&self.state));
                break;
            };
            let _one = lock(&self.asking);
            let Some(spent) = over(&lock(&self.state)) else { continue };
            let yes = ask(&spent, &self.signal);
            let mut state = lock(&self.state);
            if yes {
                state.limit_usd = spent.spent_usd + self.plan.cost_limit_usd;
            } else {
                self.stop_at_limit(&mut state);
            }
        }
        let state = lock(&self.state);
        state.at_cost_limit || self.signal.aborted()
    }

    fn with_retry<T>(&self, tally: &mut Tally, case: usize, signal: &Signal, mut attempt: impl FnMut(usize, &mut Tally) -> Result<T, Thrown>) -> Result<T, Thrown> {
        match attempt(1, tally) {
            Err(Thrown::Review(failure)) if failure.next == Next::Retry => {
                tally.add(failure.cost_usd, false);
                if let Some(transcript) = &failure.transcript {
                    tally.tries.push(transcript.clone());
                }
                if failure.wait_ms > 0 {
                    self.deps.clock.sleep(failure.wait_ms, signal);
                }
                if signal.aborted() {
                    return Err(Thrown::Review(ReviewFailure::new(failure.message, Some(0.0), Next::GiveUp)));
                }
                self.check_failures(case)?;
                tally.retries += 1;
                attempt(2, tally)
            }
            other => other,
        }
    }

    fn review_once(&self, tally: &mut Tally, case: usize, attempt: usize) -> Result<(Reviewed, Verdict), Thrown> {
        let plan = self.plan;
        let evalcase = &plan.cases[case];
        let judge_signal = &plan.judge_signal;
        let checkout = (self.deps.prepare)(&CheckoutRequest {
            repo_dir: &plan.repo_dir,
            eval_dir: &plan.eval_dir,
            base: &evalcase.base,
            head: &evalcase.head,
            rules: &plan.rules,
            tmp_root: &plan.tmp_root,
            signal: &self.signal,
        })?;
        let last = std::cell::RefCell::new(None::<String>);
        let mut run_child = |request: ChildRequest| -> Result<ChildOutput, ReviewFailure> {
            match self.deps.child.run(&request) {
                Ok(out) => {
                    *last.borrow_mut() = Some(out.transcript.clone());
                    Ok(out)
                }
                Err(failure) => {
                    *last.borrow_mut() = failure.transcript.clone();
                    Err(failure)
                }
            }
        };
        let attach = |mut failure: ReviewFailure| {
            if failure.transcript.is_none() {
                failure.transcript = last.borrow().clone();
            }
            Thrown::Review(failure)
        };
        let mut scratch: Option<PathBuf> = None;
        let reviewed = (|| -> Result<Reviewed, Thrown> {
            scratch = Some(crate::plugin_eval::trust::make_temp_dir(&plan.tmp_root, "scratch-").map_err(|error| Fault::plain(error.to_string()))?);
            if self.signal.aborted() {
                return Err(give_up("The run stopped."));
            }
            let request = ReviewRequest { checkout: &checkout, config: &plan.config, model: &plan.model, attempt, signal: self.signal.clone() };
            super::reviewer::review(&request, &mut run_child).map_err(attach)
        })();
        if let Err(error) = checkout.dispose() {
            crate::skills::debug_log_line(&format!("code review eval: {error}"));
        }
        let judged = reviewed.and_then(|reviewed| {
            tally.add(reviewed.cost_usd, reviewed.unpriced_usage);
            tally.judging = true;
            if judge_signal.aborted() {
                return Err(give_up("The run stopped."));
            }
            self.check_failures(case)?;
            let labels = evalcase.labels.clone().unwrap_or_default();
            let request = JudgeRequest {
                findings: &reviewed.findings,
                expected: &evalcase.expected_findings,
                labels: &labels,
                cwd: scratch.clone().unwrap_or_default(),
                model: &plan.model,
                effort: JUDGE_EFFORT,
                signal: judge_signal.clone(),
            };
            let verdict = self
                .with_retry(tally, case, judge_signal, |_, _| super::judge::judge(&request, &mut run_child).map_err(attach))
                .map_err(|thrown| match thrown {
                    Thrown::Review(failure) if failure.next == Next::Retry => {
                        Thrown::Review(ReviewFailure { next: Next::GiveUp, wait_ms: 0, ..failure })
                    }
                    other => other,
                })?;
            tally.add(verdict.cost_usd, verdict.unpriced_usage);
            Ok((reviewed, verdict))
        });
        if let Some(dir) = scratch {
            if let Err(error) = std::fs::remove_dir_all(&dir) {
                crate::skills::debug_log_line(&format!("code review eval: {error}"));
            }
        }
        judged
    }

    fn review_case(&self, case: usize, rep: usize) {
        let plan = self.plan;
        let evalcase = &plan.cases[case];
        // `signal.aborted || On(state, case) || await ul(state)`, the state
        // unlocked before the cost check takes it.
        let failed_too_often = || self.too_many_failed(&lock(&self.state), case);
        let skip = self.signal.aborted() || failed_too_often() || self.past_limit();
        lock(&self.state).waiting[case] -= 1;
        if skip {
            return;
        }
        let mut tally = Tally { retries: 0, cost_usd: 0.0, cost_known: true, unreported: 0, tries: Vec::new(), judging: false };
        let signal = self.signal.clone();
        let outcome = self.with_retry(&mut tally, case, &signal, |attempt, tally| self.review_once(tally, case, attempt));
        let mut cut_off = false;
        let record = match outcome {
            Ok((reviewed, verdict)) => {
                lock(&self.state).failed_in_a_row.clear();
                Review::Done {
                    rep,
                    attempts: tally.retries + 1,
                    model: reviewed.model,
                    rules: reviewed.rules,
                    cost_usd: tally.cost_usd,
                    cost_known: tally.cost_known,
                    findings: verdict.findings,
                    missed: verdict.missed,
                    notes: reviewed.notes,
                }
            }
            Err(thrown) => {
                if let Thrown::Review(failure) = &thrown {
                    tally.add(failure.cost_usd, false);
                }
                if let Thrown::Fault(fault) = &thrown {
                    if !fault.is_refusal() {
                        crate::skills::debug_log_at("ERROR", &fault.message);
                    }
                }
                let stops_run = matches!(&thrown, Thrown::Review(failure) if failure.next == Next::StopRun);
                let stopping = if tally.judging { &plan.judge_signal } else { &self.signal };
                cut_off = stopping.aborted() && !stops_run;
                if let Thrown::Review(failure) = &thrown {
                    if !cut_off {
                        tally.tries.extend(failure.transcript.clone());
                    }
                }
                let error = if cut_off { CUT_OFF.to_string() } else { thrown.message() };
                let mut state = lock(&self.state);
                state.failed_cases.entry(evalcase.name.clone()).or_insert_with(|| error.clone());
                if !cut_off {
                    if !self.too_many_failed(&state, case) {
                        state.failed_in_a_row.insert(evalcase.name.clone());
                    }
                    *state.failures.entry(evalcase.name.clone()).or_insert(0) += 1;
                }
                let many = state.failed_in_a_row.len() >= IN_A_ROW
                    && !state.at_cost_limit
                    && state.waiting.iter().enumerate().any(|(index, left)| *left > 0 && !self.too_many_failed(&state, index));
                if (stops_run || many) && !self.signal.aborted() {
                    state.stopped = Some(if stops_run {
                        error.clone()
                    } else {
                        format!(
                            "Reviews of {IN_A_ROW} cases in a row failed, so the run stopped.{}",
                            if evalcase.is_test() { String::new() } else { format!(" Last failure: {error}") }
                        )
                    });
                    state.at_cost_limit = false;
                    self.stop.abort();
                }
                Review::Failed { rep, attempts: tally.retries + 1, error, cost_usd: tally.cost_usd, cost_known: tally.cost_known }
            }
        };
        let status = if cut_off {
            "cut_off"
        } else if record.is_done() {
            "done"
        } else {
            "failed"
        };
        let (finished, cases) = {
            let mut state = lock(&self.state);
            state.ended.push(Ended { case, record, counted_usd: tally.cost_usd + tally.unreported as f64 * plan.unknown_review_usd });
            (state.ended.len(), self.case_runs(&state))
        };
        (self.deps.on_progress)(Progress { status, finished, total: plan.cases.len() * plan.config.reps, cases: &cases });
        save_failed_tries(plan, evalcase, rep, &tally.tries);
    }
}

fn save_failed_tries(plan: &Plan, case: &Case, rep: usize, tries: &[String]) {
    let Some(result_dir) = &plan.result_dir else { return };
    if tries.is_empty() || case.is_test() {
        return;
    }
    let dir = result_dir.join(FAILED_DIR).join(format!("{}-rep{rep}", case.name));
    let written = std::fs::create_dir_all(&dir).and_then(|()| {
        tries.iter().enumerate().try_for_each(|(index, transcript)| std::fs::write(dir.join(format!("failure-{}.jsonl", index + 1)), transcript))
    });
    if let Err(error) = written {
        crate::skills::debug_log_line(&format!("code review eval: {error}"));
    }
}

pub(crate) fn run_eval(plan: &Plan, deps: &Deps<'_>) -> Evaluated {
    let stop = Controller::new();
    let engine = Engine {
        plan,
        deps,
        signal: plan.signal.any(&stop.signal()),
        stop,
        state: Mutex::new(State { limit_usd: plan.cost_limit_usd, waiting: vec![plan.config.reps; plan.cases.len()], ..State::default() }),
        asking: Mutex::new(()),
    };
    let jobs: Vec<(usize, usize)> = (0..plan.cases.len()).flat_map(|case| (1..=plan.config.reps).map(move |rep| (case, rep))).collect();
    // A run with REVIEW.md reviews one case first, so that a REVIEW.md that
    // doesn't load stops it before the others start.
    let first = usize::from(!plan.rules.is_empty()).min(jobs.len());
    for group in [&jobs[..first], &jobs[first..]] {
        let queue = Mutex::new(group.iter().copied());
        std::thread::scope(|scope| {
            for _ in 0..AT_ONCE.min(group.len()) {
                scope.spawn(|| loop {
                    let next = lock(&queue).next();
                    let Some((case, rep)) = next else { break };
                    engine.review_case(case, rep);
                });
            }
        });
    }
    let state = lock(&engine.state);
    let cases = engine.case_runs(&state);
    let unscored = cases
        .iter()
        .filter(|run| !scored(run, plan.config.reps))
        .map(|run| {
            let why = state.failed_cases.get(&run.case.name).cloned().unwrap_or_else(|| "The run stopped before all its reviews were done.".into());
            (run.case.name.clone(), why)
        })
        .collect();
    let stopped = state.stopped.clone().or_else(|| {
        (plan.signal.aborted() && cases.iter().any(|run| !complete(run, plan.config.reps))).then(|| "The run was interrupted.".to_string())
    });
    Evaluated { cases, unscored, stopped, at_cost_limit: state.at_cost_limit }
}

pub(crate) struct RunEnv<'a> {
    pub(crate) now: &'a (dyn Fn() -> DateTime<Utc> + Sync),
    pub(crate) random: &'a mut dyn FnMut() -> f64,
    pub(crate) version: &'a str,
    pub(crate) cost_limit: f64,
    pub(crate) model: &'a str,
    pub(crate) model_allowed: bool,
    pub(crate) in_sandbox: bool,
    pub(crate) ask: Option<&'a (dyn Fn(&str, &Signal) -> bool + Sync)>,
    pub(crate) signal: Signal,
    pub(crate) judge_signal: Signal,
    pub(crate) print: &'a mut dyn FnMut(&str),
    pub(crate) progress: &'a (dyn Fn(&str) + Sync),
    pub(crate) deny_rules: &'a dyn Fn(&Path) -> Result<Vec<String>, Fault>,
    pub(crate) confined_path: &'a dyn Fn(&Path) -> String,
    pub(crate) child: &'a dyn Fn(Confinement) -> Box<dyn ChildRunner>,
    pub(crate) prepare: Prepare<'a>,
    pub(crate) clock: &'a dyn Clock,
    pub(crate) work_root: &'a dyn Fn() -> std::io::Result<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RunArgs {
    pub(crate) sample: Option<String>,
    pub(crate) go_on: bool,
    pub(crate) max_cost: Option<String>,
}

fn not_started(code: &'static str, message: &str) -> Outcome {
    refused(code, &format!("{message} Nothing was started."))
}

fn js_number_of(text: &str) -> f64 {
    let trimmed = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if trimmed.is_empty() {
        return 0.0;
    }
    let radix = |prefix: &str, radix: u32| {
        trimmed
            .strip_prefix(prefix)
            .or_else(|| trimmed.strip_prefix(&prefix.to_uppercase()))
            .map(|digits| if digits.is_empty() { f64::NAN } else { u128::from_str_radix(digits, radix).map_or(f64::NAN, |n| n as f64) })
    };
    if let Some(n) = radix("0x", 16).or_else(|| radix("0o", 8)).or_else(|| radix("0b", 2)) {
        return n;
    }
    let unsigned = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if unsigned == "Infinity" {
        return if trimmed.starts_with('-') { f64::NEG_INFINITY } else { f64::INFINITY };
    }
    static DECIMAL: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$").expect("decimal"));
    if DECIMAL.is_match(trimmed) { trimmed.parse().unwrap_or(f64::NAN) } else { f64::NAN }
}

fn merged(sample: &[Case], kept: &[CaseRun], fresh: &[CaseRun]) -> Vec<CaseRun> {
    sample
        .iter()
        .map(|case| match kept.iter().find(|run| run.case.same_change(case)) {
            Some(run) => CaseRun { case: case.clone(), reviews: run.reviews.clone() },
            None => fresh.iter().find(|run| run.case.same_change(case)).cloned().unwrap_or_else(|| CaseRun { case: case.clone(), reviews: Vec::new() }),
        })
        .collect()
}

pub(crate) fn run(place: &Place, args: &RunArgs, env: &mut RunEnv<'_>) -> Outcome {
    static SAMPLE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^(?:[6-9]|[1-9][0-9]+)$").expect("sample"));
    if args.sample.as_deref().is_some_and(|sample| !SAMPLE.is_match(sample)) {
        return not_started("bad_usage", "--sample takes a whole number of 6 or more.");
    }
    let limit = args.max_cost.as_deref().map_or(env.cost_limit, js_number_of);
    if !limit.is_finite() || limit <= 0.0 {
        return not_started("bad_usage", "--max-cost takes a number of dollars above 0.");
    }
    let model = env.model;
    if !env.model_allowed {
        return not_started("model_blocked", &format!("The eval runs on {model}, which your settings or your organization don't allow."));
    }
    if crate::fable_consent::switch_needs_prompt(model) {
        return not_started("model_blocked", &format!(
            "{model} is billed to usage credits on your plan. Agree to that in /model first, with usage credits on, or name another model."
        ));
    }
    let set = match super::load_set(place) {
        Ok(set) => set,
        Err(Outcome::Refused { code: "no_set", message }) => return Outcome::Refused { code: "no_set", message },
        Err(Outcome::Refused { code, message }) => return Outcome::Refused { code, message: format!("{message}\nNothing was started.") },
        Err(other) => return other,
    };
    let config = set.config.clone();
    let reps = config.reps;
    if set.cases.is_empty() {
        return not_started("no_cases", "The eval set has no cases yet. /eval-builder finds some with you.");
    }
    let deny_rules = match (env.deny_rules)(&place.repo_dir) {
        Ok(rules) => rules,
        Err(fault) => return not_started("bad_settings", &fault.message),
    };
    let path = (env.confined_path)(&place.repo_dir);
    let rules = match super::rules::review_md_files(&place.repo_dir) {
        Ok(rules) => rules,
        Err(fault) => return not_started("bad_review_md", &fault.message),
    };
    let (runs, _) = super::store::runs(&place.eval_dir);
    let reviewed: HashSet<String> = runs.iter().flat_map(|run| run.cases.iter().filter(|c| !c.reviews.is_empty()).map(|c| c.case.head.clone())).collect();
    let drawn = super::scores::draw_tests(&set.cases, env.random, &reviewed);
    let cases: Vec<Case> = drawn.clone().unwrap_or_else(|| set.cases.clone());
    let seen_tests = cases.iter().filter(|c| c.is_test() && reviewed.contains(&c.head)).count();
    let rewritten = drawn.as_ref().map(|cases| super::cases_file::rewrite(&set.cases_text, cases));
    let wanted = args.sample.as_deref().map_or(cases.len(), |n| n.parse::<f64>().map_or(usize::MAX, |n| n as usize));
    let picked = sample(&cases, wanted);
    let review_md = rules.first().map(|rule| rule.text.clone());
    let started = (env.now)();
    let head = RunHead {
        run: run_name(started),
        reviewer: Party { name: super::reviewer::NAME.into(), version: env.version.into(), model: model.into() },
        judge: JudgeInfo { version: env.version.into(), model: model.into(), effort: JUDGE_EFFORT.into() },
        config: config.clone(),
        rules: rules.clone(),
        set_cases: cases.len(),
    };
    let planned = result(&head, false, None, picked.iter().map(|case| CaseRun { case: case.clone(), reviews: Vec::new() }).collect());
    let unlike: Vec<String> = differences(baseline(&runs, &planned).unwrap_or(&planned), &planned)
        .into_iter()
        .filter(|name| name != "REVIEW.md" && name != "cases")
        .collect();
    let continued = if args.go_on { runs.last() } else { None };
    if args.go_on {
        let Some(last) = continued.filter(|run| run.partial && run.stopped.is_some()) else {
            return not_started("nothing_to_continue", "There is no stopped run to go on with. Run this again without --continue.");
        };
        let differ = differences(last, &planned);
        if !differ.is_empty() {
            return not_started(
                "continue_unlike",
                &format!(
                    "Run {} differs from this one in: {}, so this can't go on with it. Change that back, or run this again without --continue, which reviews every case again.",
                    last.run,
                    differ.join(", ")
                ),
            );
        }
    }
    let kept: Vec<CaseRun> = continued.map_or(Vec::new(), |run| run.cases.iter().filter(|c| complete(c, reps)).cloned().collect());
    let todo: Vec<Case> = picked.iter().filter(|case| !kept.iter().any(|run| run.case.same_change(case))).cloned().collect();
    let size = Size::of(&todo, reps);
    let cost = review_cost(&config.level, model, &runs);
    if let Some(cost) = cost.filter(|cost| cost.low * size.reviews as f64 > limit) {
        return not_started(
            "over_cost_limit",
            &format!(
                "This run would cost {}, more than its limit of {}. Allow more with --max-cost{}.",
                estimate(size.reviews, cost),
                money(limit),
                if todo.len() > SMALL_SAMPLE && continued.is_none() { ", or review fewer PRs with --sample" } else { "" }
            ),
        );
    }
    if env.in_sandbox {
        return refused(
            "in_sandbox",
            "Reviews can't run inside Claude Code's sandbox, so nothing was started. Type this command after ! in Claude Code, or in a terminal in this repo.",
        );
    }
    let result_dir = place.eval_dir.join(RESULTS_DIR).join(&head.run);
    let made = super::store::ensure_results(&place.eval_dir)
        .and_then(|()| std::fs::create_dir(&result_dir).map_err(|error| FsError::io(&error, "mkdir", &result_dir)));
    if let Err(error) = made {
        return not_started(
            "results_unwritable",
            &format!(
                "No folder for this run's result could be made in {} {}. If another run started in the same second, start this one again.",
                place.eval_dir.join(RESULTS_DIR).display(),
                error.because()
            ),
        );
    }
    let mut work: Option<PathBuf> = None;
    let outcome = (|| -> Outcome {
        if let Some(rewritten) = &rewritten {
            if let Err(error) = super::cases_file::write_cases(place, &rewritten.text) {
                return not_started("cases_unwritable", &format!("The test cases were drawn, but {CASES_FILE} could not be written to mark them {}.", error.because()));
            }
        }
        let tests = cases.iter().filter(|c| c.is_test()).count();
        let mut intro: Vec<String> = Vec::new();
        if let Some(rewritten) = &rewritten {
            intro.push(format!(
                "Marked {tests} of the {} cases as test cases, drawn by chance. From now on their results show as totals only. Commit {CASES_FILE} to keep the draw.",
                cases.len()
            ));
            if seen_tests > 0 {
                intro.push(format!(
                    "{seen_tests} of them {} in earlier runs, so you may have tuned on {}.",
                    plural(seen_tests as f64, "was", "were"),
                    plural(seen_tests as f64, "it", "them")
                ));
            }
            if !rewritten.kept_layout {
                intro.push(super::cases_file::REWRITTEN.into());
            }
        }
        if let Some(last) = continued {
            intro.push(format!("Going on with run {}, which finished {} of {} {}.", last.run, kept.len(), picked.len(), words(picked.len(), "case")));
        }
        intro.push(format!("{}{}", size.text, if picked.len() < cases.len() { format!(", {} of {} cases", picked.len(), cases.len()) } else { String::new() }));
        intro.push(format!(
            "Estimated cost: {}. Cost limit: {}. {}",
            cost.map_or_else(|| format!("not known yet at level {}", config.level), |cost| estimate(size.reviews, cost)),
            money(limit),
            if env.ask.is_some() { "Past it, the run asks whether to go on." } else { "The run stops early once its reviews cost more than that." }
        ));
        intro.push(super::price_note(model).into());
        intro.push(format!("Reviewer: /code-review (local), {model}, level {}, findings limit {}", config.level, config.max_findings.text()));
        intro.push(match &review_md {
            None => "REVIEW.md: none in this repo, so the reviews run without one".into(),
            Some(text) if text.trim().is_empty() => "REVIEW.md: the one at the top of your working copy, which is empty".into(),
            Some(text) => {
                let lines = count(text.trim_end(), "\n") + 1;
                format!("REVIEW.md: the one at the top of your working copy, {lines} {}", words(lines, "line"))
            }
        });
        intro.extend(super::rules::folder_review_md_note(&place.repo_dir));
        intro.extend(set.notes.iter().cloned());
        if !unlike.is_empty() {
            intro.push(format!("Unlike the run that it will be compared with in: {}. The two can't show what REVIEW.md does.", unlike.join(", ")));
        }
        intro.push(String::new());
        (env.print)(&intro.join("\n"));
        let tmp_root = match (env.work_root)().and_then(|root| crate::plugin_eval::trust::make_temp_dir(&root, "work-")) {
            Ok(dir) => dir,
            Err(error) => return refused("crashed", &error.to_string()),
        };
        work = Some(tmp_root.clone());
        let plan = Plan {
            model: model.into(),
            repo_dir: place.repo_dir.clone(),
            eval_dir: place.eval_dir.clone(),
            cases: todo.clone(),
            config: config.clone(),
            rules: rules.clone(),
            tmp_root,
            signal: env.signal.clone(),
            judge_signal: env.judge_signal.clone(),
            result_dir: Some(result_dir.clone()),
            cost_limit_usd: limit,
            unknown_review_usd: cost.map_or(0.0, |cost| cost.high).max(HIGH_COST.high),
        };
        let failed = AtomicUsize::new(0);
        let saving = Mutex::new(());
        let now = env.now;
        let progress = env.progress;
        let on_progress = |p: Progress<'_>| {
            let failed = failed.fetch_add(usize::from(p.status == "failed"), Ordering::SeqCst) + usize::from(p.status == "failed");
            let so_far = result(&head, true, Some("The run is still under way, or was ended before it finished.".into()), merged(&picked, &kept, p.cases));
            let elapsed = (now() - started).num_milliseconds() as f64;
            let left = js_round(elapsed * (p.total - p.finished) as f64 / p.finished as f64 / 60_000.0);
            if p.cases.iter().any(|run| run.reviews.iter().any(Review::is_done)) {
                let _one = lock(&saving);
                let _ = super::store::save(&place.eval_dir, &so_far);
            }
            if p.status != "cut_off" {
                let cost = super::show::run_cost(&result(&head, true, None, p.cases.to_vec()));
                progress(&format!(
                    "Reviews ended: {} of up to {}{}. Cost so far: {cost}{}\n",
                    p.finished,
                    p.total,
                    if failed > 0 { format!(" ({failed} failed)") } else { String::new() },
                    if p.finished >= 2 * AT_ONCE && left > 0.0 { format!(". About {} min left", super::format::js_number(left)) } else { String::new() }
                ));
            }
        };
        let ask_text = env.ask;
        let ask = |spent: &Spent, signal: &Signal| -> bool {
            let Some(ask) = ask_text else { return false };
            ask(
                &format!(
                    "This run {} {}, more than its limit of {}. Go on, for up to {} more?",
                    if spent.is_known { "has cost" } else { "may have cost" },
                    money(spent.spent_usd),
                    money(spent.limit_usd),
                    money(limit)
                ),
                signal,
            )
        };
        let child = (env.child)(Confinement { deny_rules: deny_rules.clone(), path: path.clone() });
        let deps = Deps {
            prepare: env.prepare,
            child: child.as_ref(),
            clock: env.clock,
            ask: if ask_text.is_some() { Some(&ask) } else { None },
            on_progress: &on_progress,
        };
        let ran = run_eval(&plan, &deps);
        let finished = result(
            &head,
            ran.stopped.is_some() || kept.is_empty() && ran.unscored.len() == todo.len(),
            ran.stopped.clone(),
            merged(&picked, &kept, &ran.cases),
        );
        let reviews: Vec<&Review> = ran.cases.iter().flat_map(|c| &c.reviews).collect();
        if let Some(stopped) = ran.stopped.as_ref().filter(|_| !reviews.iter().any(|r| r.is_done())) {
            let partial = result(&head, true, ran.stopped.clone(), ran.cases.clone());
            let failed_dir = result_dir.join(FAILED_DIR);
            let kept_output = std::fs::metadata(&failed_dir).is_ok();
            return refused(
                "stopped",
                &format!(
                    "{}\nThe run stopped after {} {} ({}), and none had finished, so it didn't save a result.{}",
                    vc(stopped),
                    reviews.len(),
                    words(reviews.len(), "review"),
                    if partial.reviews_without_cost > 0 && partial.cost_usd == 0.0 { "unknown cost".to_string() } else { super::show::run_cost(&partial) },
                    if kept_output { format!(" Any output of failed tries is in {}, except for test cases.", failed_dir.display()) } else { String::new() }
                ),
            );
        }
        let saved = {
            let _one = lock(&saving);
            super::store::save(&place.eval_dir, &finished)
        };
        let (all_runs, _) = super::store::runs(&place.eval_dir);
        let comparison = compared(&all_runs, &finished, &cases);
        let mut lines = vec![super::show::summary(&finished, comparison.as_ref(), last_whole(&all_runs).is_some_and(|run| run.run == finished.run))];
        if !ran.unscored.is_empty() && ran.stopped.is_none() {
            lines.push("Why:".into());
            for (name, why) in &ran.unscored {
                let shown = if cases.iter().any(|c| &c.name == name && c.is_test()) { "a review of this test case failed".to_string() } else { vc(why) };
                lines.push(format!("  {name}: {shown}"));
            }
            lines.push("A new run tries these cases again, with all the others. That helps only where the fault was a temporary one.".into());
            lines.push(String::new());
        }
        if comparison.is_none() && !finished.partial {
            lines.push("No earlier whole run to compare with.".into());
        }
        lines.push(match &saved {
            Ok(path) => format!("Results: {}", path.display()),
            Err(errors) => format!("{}. Only the summary above is left of it.", errors.join("\n")),
        });
        lines.push(String::new());
        let text = lines.join("\n");
        if saved.is_err() {
            return Outcome::Partly { code: "result_not_saved", stdout: text };
        }
        if ran.stopped.is_some() {
            let each = if finished.cost_usd > 0.0 { review_cost(&config.level, model, std::slice::from_ref(&finished)) } else { None };
            let left = finished.cases.iter().filter(|c| !complete(c, reps)).count() * reps;
            let over = each.is_some_and(|each| each.high * left as f64 > limit);
            return Outcome::Partly {
                code: if ran.at_cost_limit { "cost_limit" } else { "stopped" },
                stdout: format!(
                    "{text}{}To go on with only the cases that aren't finished, run the same command with --continue{}.\n",
                    each.map_or(String::new(), |each| format!(
                        "The {left} {} left would cost {} at this run's cost per review. ",
                        words(left, "review"),
                        estimate(left, each)
                    )),
                    if over { ", and a --max-cost above that" } else { "" }
                ),
            };
        }
        if ran.unscored.is_empty() {
            Outcome::Done(text)
        } else {
            Outcome::Partly { code: "cases_unscored", stdout: text }
        }
    })();
    if let Some(dir) = work {
        if let Err(error) = std::fs::remove_dir_all(&dir) {
            crate::skills::debug_log_line(&format!("code review eval: {error}"));
        }
    }
    let _ = std::fs::remove_dir(&result_dir);
    outcome
}

struct Stops {
    controller: Controller,
    judging: Controller,
    exit_code: AtomicI32,
}

fn interrupt(stops: &Stops, code: i32) {
    let mut err = std::io::stderr().lock();
    if !stops.controller.signal().aborted() {
        stops.exit_code.store(code, Ordering::SeqCst);
        stops.controller.abort();
        if code == 130 {
            let _ = err.write_all(
                b"\nStopping the reviews that are under way, and scoring those that finished. Press Ctrl+C again to stop at once and lose what isn't scored yet.\n",
            );
            return;
        }
        let _ = err.write_all(b"\nStopping the reviews that are under way.\n");
    } else if !stops.judging.signal().aborted() {
        let _ = err.write_all(b"\nStopping at once.\n");
    }
    stops.judging.abort();
}

fn watch_signals(stops: Arc<Stops>) -> Option<tokio::task::JoinHandle<()>> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    Some(handle.spawn(async move {
        use crate::platform::{SIGHUP, SIGINT, SIGTERM};
        let Ok(mut signals) = crate::platform::Signals::new(&[SIGINT, SIGTERM, SIGHUP]) else {
            return;
        };
        loop {
            let code = match signals.recv().await {
                SIGINT => 130,
                SIGTERM => 143,
                _ => 129,
            };
            interrupt(&stops, code);
        }
    }))
}

static TYPED_LINES: LazyLock<Mutex<Receiver<Option<String>>>> = LazyLock::new(|| {
    {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let stdin = std::io::stdin();
            loop {
                let mut line = String::new();
                match stdin.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let _ = send.send(None);
                        return;
                    }
                    Ok(_) => {
                        if send.send(Some(line.trim_end_matches(['\n', '\r']).to_string())).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Mutex::new(receive)
    }
});

const TYPED_AHEAD_MS: u128 = 200;

fn ask_on_terminal(question: &str, stops: &Stops, signal: &Signal) -> bool {
    static YES: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^y(?:es)?$").expect("yes"));
    let signal = stops.controller.signal().any(signal);
    if signal.aborted() {
        return false;
    }
    let prompt = format!("{question} [y/N] ");
    eprint!("{prompt}");
    let asked = Instant::now();
    let lines = lock(&TYPED_LINES);
    loop {
        if signal.aborted() {
            return false;
        }
        match lines.recv_timeout(Duration::from_millis(50)) {
            Ok(Some(line)) => {
                if asked.elapsed().as_millis() < TYPED_AHEAD_MS {
                    eprint!("{prompt}");
                    continue;
                }
                return YES.is_match(line.trim());
            }
            Ok(None) | Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn random_unit() -> f64 {
    (uuid::Uuid::new_v4().as_u128() >> 75) as f64 / (1u128 << 53) as f64
}

fn work_root() -> std::io::Result<PathBuf> {
    use crate::platform::DirBuilderExt;
    let cache = crate::runtime_env::var_os("XDG_CACHE_HOME").map(PathBuf::from).filter(|dir| dir.is_absolute());
    let base = cache.unwrap_or_else(|| crate::platform::home_dir().unwrap_or_default().join(".cache"));
    let dir = base.join("claude").join("tmp");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    crate::platform::set_mode(&dir, 0o700)?;
    Ok(dir)
}

fn real_deny_rules(repo: &Path) -> Result<Vec<String>, Fault> {
    let real = crate::platform::canonicalize(repo).map_err(|error| Fault::plain(FsError::io(&error, "realpath", repo).message))?;
    super::child::deny_rules(repo, &real)
}

pub(crate) fn handle(cwd: &Path, eval_dir: Option<&str>, opts: &Opts, gate: Gate, trusted: &dyn Fn(&Path) -> bool) -> i32 {
    let stops = Arc::new(Stops { controller: Controller::new(), judging: Controller::new(), exit_code: AtomicI32::new(0) });
    let watcher = watch_signals(stops.clone());
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let args = RunArgs { sample: opts.text("sample"), go_on: opts.flag("continue"), max_cost: opts.text("maxCost") };
    let asking = |question: &str, signal: &Signal| ask_on_terminal(question, &stops, signal);
    let outcome = super::gated("run", cwd, eval_dir, gate, trusted, &mut |place| {
        let mut random = random_unit;
        let mut print = |text: &str| {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(text.as_bytes());
            let _ = out.flush();
        };
        let progress = |text: &str| {
            let _ = std::io::stderr().lock().write_all(text.as_bytes());
        };
        let clock = WallClock::new();
        let version = crate::config::VERSION;
        let model = super::eval_model(opts.text("model").as_deref());
        let child = |confinement: Confinement| -> Box<dyn ChildRunner> { Box::new(ClaudeChild { confinement, version: version.to_string() }) };
        let mut env = RunEnv {
            now: &Utc::now,
            random: &mut random,
            version,
            cost_limit: super::cost_limit(),
            model: &model,
            model_allowed: crate::model::access::allowed_ignoring_overrides(&model),
            in_sandbox: crate::env_registry::env_bool("SANDBOX_RUNTIME"),
            ask: if interactive { Some(&asking) } else { None },
            signal: stops.controller.signal(),
            judge_signal: stops.judging.signal(),
            print: &mut print,
            progress: &progress,
            deny_rules: &real_deny_rules,
            confined_path: &super::child::confined_path,
            child: &child,
            prepare: &super::checkout::prepare,
            clock: &clock,
            work_root: &work_root,
        };
        Ok(run(place, &args, &mut env))
    });
    if let Some(watcher) = watcher {
        watcher.abort();
    }
    super::finish(super::ending(outcome, stops.exit_code.load(Ordering::SeqCst)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_review_eval::schema::{read_cases, read_config};

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Temp {
            let dir = std::env::temp_dir().join(format!("cre-run-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("temp");
            Temp(crate::platform::canonicalize(dir).expect("canonical"))
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const SHA_A: &str = "1111111111111111111111111111111111111111";

    fn cases(n: usize) -> Vec<Case> {
        let mut text = String::from("cases:\n");
        for i in 0..n {
            text.push_str(&format!("  - name: c{i}\n    base: \"{SHA_A}\"\n    head: \"{:040x}\"\n    expected_findings: []\n", i + 2));
        }
        read_cases(&text, "cases.yaml").expect("cases")
    }

    fn reviewed(cost: f64) -> ChildOutput {
        ChildOutput {
            commands: vec!["code-review".into()],
            command: Some("code_review".into()),
            fork_prompt: Some("review".into()),
            fork_text: Some("[]".into()),
            fork_status: Some("completed".into()),
            tool_calls: vec![super::super::child::ToolCall { input: None, failed: false, denied: false, output: "diff --git a/x b/x\n".into() }],
            models: vec!["claude-sonnet-5-5".into()],
            cost_usd: Some(cost),
            transcript: "{\"type\":\"result\"}\n".into(),
            ..ChildOutput::default()
        }
    }

    struct Scripted {
        answers: Mutex<HashMap<String, Vec<Result<ChildOutput, ReviewFailure>>>>,
    }

    impl ChildRunner for Scripted {
        fn run(&self, request: &ChildRequest) -> Result<ChildOutput, ReviewFailure> {
            assert_eq!(request.model, "claude-sonnet-5-5");
            if request.json_schema.is_some() {
                return Ok(ChildOutput {
                    structured: Some(serde_json::json!({"results": [{"number": 1, "reason": "matched", "findings": [1]}]})),
                    models: vec![request.model.clone()],
                    cost_usd: Some(0.25),
                    ..ChildOutput::default()
                });
            }
            let case = request.cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let mut answers = lock(&self.answers);
            let queue = answers.get_mut(&case).expect("scripted case");
            queue.remove(0)
        }
    }

    struct NoWait;

    impl Clock for NoWait {
        fn sleep(&self, _ms: u64, _signal: &Signal) {}
        fn monotonic_ms(&self) -> u64 {
            0
        }
    }

    fn prepare(request: &CheckoutRequest<'_>) -> Result<Checkout, Fault> {
        let root = crate::plugin_eval::trust::make_temp_dir(request.tmp_root, "src-").map_err(|e| Fault::plain(e.to_string()))?;
        let dir = root.join(&request.head[36..]);
        std::fs::create_dir(&dir).map_err(|e| Fault::plain(e.to_string()))?;
        Ok(Checkout { dir, base: request.base.into(), head: request.head.into(), rules_commit: String::new(), review_md_committed: false, root })
    }

    fn engine(cases: Vec<Case>, rules: bool, limit: f64, script: Vec<(usize, Vec<Result<ChildOutput, ReviewFailure>>)>) -> (Evaluated, Vec<&'static str>) {
        let temp = Temp::new();
        let plan = Plan {
            model: "claude-sonnet-5-5".into(),
            repo_dir: temp.0.clone(),
            eval_dir: temp.0.join("eval"),
            cases,
            config: read_config("version: 1\nreps: 1\n").expect("config"),
            rules: if rules { vec![RuleFile { path: "REVIEW.md".into(), text: "x".into() }] } else { Vec::new() },
            tmp_root: temp.0.clone(),
            signal: Signal::never(),
            judge_signal: Signal::never(),
            result_dir: None,
            cost_limit_usd: limit,
            unknown_review_usd: 6.0,
        };
        let child = Scripted { answers: Mutex::new(script.into_iter().map(|(i, answers)| (format!("{:04x}", i + 2), answers)).collect()) };
        let statuses = Mutex::new(Vec::new());
        let on_progress = |p: Progress<'_>| lock(&statuses).push(p.status);
        let deps = Deps { prepare: &prepare, child: &child, clock: &NoWait, ask: None, on_progress: &on_progress };
        let ran = run_eval(&plan, &deps);
        let statuses = statuses.into_inner().expect("statuses");
        (ran, statuses)
    }

    fn failure(message: &str, cost: Option<f64>, next: Next) -> ReviewFailure {
        ReviewFailure::new(message, cost, next)
    }

    #[test]
    fn selected_eval_model_runs_the_review_and_the_paid_judge() {
        let mut input = cases(1);
        input[0].expected_findings.push(super::super::schema::Expected {
            file: "x".into(), line: None, severity: "important".into(), summary: "missing check".into(),
            failure_scenario: "bad input".into(), extra: Default::default(),
        });
        let mut review = reviewed(1.0);
        review.fork_text = Some(r#"[{"file":"x","line":1,"summary":"missing check"}]"#.into());
        let (ran, _) = engine(input, false, 100.0, vec![(0, vec![Ok(review)])]);
        match &ran.cases[0].reviews[0] {
            Review::Done { findings, cost_usd, .. } => {
                assert_eq!(findings[0].judgement.matched_expected, [0]);
                assert_eq!(*cost_usd, 1.25);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_failed_try_is_retried_once_and_its_cost_counts() {
        let (ran, statuses) = engine(cases(1), false, 100.0, vec![(0, vec![Err(failure("busy", Some(0.5), Next::Retry)), Ok(reviewed(1.0))])]);
        assert_eq!(statuses, ["done"]);
        assert!(ran.stopped.is_none() && ran.unscored.is_empty());
        match &ran.cases[0].reviews[0] {
            Review::Done { attempts, cost_usd, cost_known, .. } => assert_eq!((*attempts, *cost_usd, *cost_known), (2, 1.5, true)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_failure_that_stops_the_run_leaves_the_rest_unstarted() {
        let (ran, statuses) = engine(cases(3), true, 100.0, vec![(0, vec![Err(failure("Claude Code failed: Not logged in", None, Next::StopRun))])]);
        assert_eq!(statuses, ["failed"]);
        assert_eq!(ran.stopped.as_deref(), Some("Claude Code failed: Not logged in"));
        assert!(!ran.at_cost_limit);
        assert_eq!(ran.unscored.len(), 3);
        assert_eq!(ran.unscored[0], ("c0".to_string(), "Claude Code failed: Not logged in".to_string()));
        assert_eq!(ran.unscored[1].1, "The run stopped before all its reviews were done.");
        match &ran.cases[0].reviews[0] {
            Review::Failed { cost_known, .. } => assert!(!cost_known),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn past_the_cost_limit_with_nobody_to_ask_no_more_reviews_start() {
        let (ran, _) = engine(cases(3), true, 0.5, vec![(0, vec![Ok(reviewed(1.0))])]);
        assert!(ran.at_cost_limit);
        assert_eq!(ran.stopped, Some(format!("The run's reviews cost more than its limit of {}, so it started no more.", money(0.5))));
        assert_eq!(ran.cases.iter().map(|c| c.reviews.len()).collect::<Vec<_>>(), [1, 0, 0]);
    }

    #[test]
    fn three_cases_failing_in_a_row_stop_the_run() {
        let give_up = |m: &str| Err(failure(m, Some(0.0), Next::GiveUp));
        let script = (0..8).map(|i| (i, vec![give_up(&format!("failure {i}"))])).collect();
        let (ran, _) = engine(cases(8), true, 100.0, script);
        let stopped = ran.stopped.expect("stopped");
        assert!(stopped.starts_with("Reviews of 3 cases in a row failed, so the run stopped. Last failure: "), "{stopped}");
    }

    #[test]
    fn numbers_read_as_javascript_reads_them() {
        assert_eq!(js_number_of(" 12.5 "), 12.5);
        assert_eq!(js_number_of("0x10"), 16.0);
        assert_eq!(js_number_of(""), 0.0);
        assert!(js_number_of("12abc").is_nan());
        assert!(js_number_of("inf").is_nan());
        assert_eq!(js_number_of("-Infinity"), f64::NEG_INFINITY);
    }

    #[test]
    fn bad_options_start_nothing() {
        let place = Place { repo_dir: "/nonexistent-repo".into(), eval_dir: "/nonexistent-repo/eval".into() };
        let mut random = || 0.0;
        let mut print = |_: &str| {};
        let deny = |_: &Path| -> Result<Vec<String>, Fault> { Ok(Vec::new()) };
        let path = |_: &Path| String::new();
        let child = |_: Confinement| -> Box<dyn ChildRunner> { Box::new(Scripted { answers: Mutex::new(HashMap::new()) }) };
        let root = || -> std::io::Result<PathBuf> { Ok(PathBuf::from("/nonexistent-root")) };
        let mut env = RunEnv {
            now: &Utc::now,
            random: &mut random,
            version: "2.1.337",
            cost_limit: 100.0,
            model: "claude-sonnet-5-5",
            model_allowed: true,
            in_sandbox: false,
            ask: None,
            signal: Signal::never(),
            judge_signal: Signal::never(),
            print: &mut print,
            progress: &|_: &str| {},
            deny_rules: &deny,
            confined_path: &path,
            child: &child,
            prepare: &prepare,
            clock: &NoWait,
            work_root: &root,
        };
        let sample = run(&place, &RunArgs { sample: Some("5".into()), ..RunArgs::default() }, &mut env);
        assert_eq!(sample, refused("bad_usage", "--sample takes a whole number of 6 or more. Nothing was started."));
        let cost = run(&place, &RunArgs { max_cost: Some("0".into()), ..RunArgs::default() }, &mut env);
        assert_eq!(cost, refused("bad_usage", "--max-cost takes a number of dollars above 0. Nothing was started."));
        env.model_allowed = false;
        assert!(matches!(run(&place, &RunArgs::default(), &mut env), Outcome::Refused { code: "model_blocked", .. }));
    }
}
