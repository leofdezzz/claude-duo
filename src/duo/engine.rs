//! The protocol: what each peer must do next, and which moves are legal.
//!
//! Pure database logic, no git and no processes. Two properties hold by
//! construction and are checked by the simulation test at the bottom:
//!
//! * while a run is not done, at least one peer has something to do, so the
//!   two can never wait for each other;
//! * every loop (debate, review, hand-off, verification) has a counter, so a
//!   run always ends.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::store::*;

/// Finished tasks an agent may have waiting for review before claiming more.
const MAX_IN_REVIEW: usize = 2;
/// Shortest text accepted where a rubber stamp would defeat the point.
const MIN_REASON: usize = 15;

/// A joint plan as proposed in the debate.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub summary: String,
    /// Required in a counter-plan: what was wrong with the previous one.
    #[serde(default)]
    pub objections: Vec<String>,
    #[serde(default)]
    pub decisions: Vec<String>,
    #[serde(default)]
    pub setup: Vec<String>,
    #[serde(default)]
    pub checks: Vec<String>,
    #[serde(default)]
    pub no_checks_reason: String,
    pub tasks: Vec<TaskSpec>,
}

/// What a peer has to do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Duty {
    Analyze,
    Draft {
        version: i64,
    },
    Vote {
        version: i64,
        last: bool,
    },
    /// Judge the other peer's task.
    Review(String),
    /// Keep working on the claimed task.
    Continue(String),
    /// Answer the reviewer's (or the merge's) objections.
    Fix(String),
    Claim(String),
    Verify,
    Wait(String),
    Paused(String),
    Done,
}

impl Duty {
    pub fn is_actionable(&self) -> bool {
        !matches!(self, Duty::Wait(_) | Duty::Paused(_) | Duty::Done)
    }

    /// Human-readable status; keep this separate from the stable duty key.
    pub fn description(&self) -> String {
        match self {
            Duty::Analyze => "analyzing".into(),
            Duty::Draft { version } => format!("drafting plan v{version}"),
            Duty::Vote { version, last } => {
                if *last {
                    format!("reviewing plan v{version} (final round)")
                } else {
                    format!("reviewing plan v{version}")
                }
            }
            Duty::Review(task) => format!("reviewing {task}"),
            Duty::Continue(task) => format!("working on {task}"),
            Duty::Fix(task) => format!("fixing {task}"),
            Duty::Claim(task) => format!("claiming {task}"),
            Duty::Verify => "verifying the result".into(),
            Duty::Wait(reason) if reason.is_empty() => "waiting".into(),
            Duty::Wait(reason) => format!("waiting: {reason}"),
            Duty::Paused(reason) if reason.is_empty() => "paused".into(),
            Duty::Paused(reason) => format!("paused: {reason}"),
            Duty::Done => "done".into(),
        }
    }

    /// Stable identity, used to count nudges for the same pending duty.
    pub fn key(&self) -> String {
        format!("{self:?}")
    }
}

// ── File patterns ───────────────────────────────────────────────────────

/// Normalize a repo-relative path or glob; a trailing slash means the folder.
pub fn normalize_pattern(raw: &str) -> Result<String> {
    let mut text = raw.trim().replace('\\', "/");
    while let Some(rest) = text.strip_prefix("./") {
        text = rest.to_string();
    }
    ensure!(!text.is_empty(), "empty file pattern");
    let bytes = text.as_bytes();
    let drive = bytes.len() > 1 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic();
    ensure!(
        !text.starts_with('/') && !text.starts_with('~') && !drive,
        "file pattern '{raw}' must be relative to the repository root"
    );
    ensure!(
        !text.split('/').any(|part| part == ".."),
        "file pattern '{raw}' must not contain '..'"
    );
    if text.ends_with('/') {
        text.push_str("**");
    }
    glob::Pattern::new(&text).map_err(|e| anyhow::anyhow!("bad file pattern '{raw}': {e}"))?;
    Ok(text)
}

fn wildcard_at(pattern: &str) -> Option<usize> {
    pattern.find(['*', '?', '['])
}

/// Whether `pattern` covers `path`. A plain folder name covers its contents.
pub fn pattern_covers(pattern: &str, path: &str) -> bool {
    let options = glob::MatchOptions {
        case_sensitive: !cfg!(windows),
        require_literal_separator: false,
        require_literal_leading_dot: false,
    };
    let folder = pattern.trim_end_matches("/**").trim_end_matches('/');
    glob::Pattern::new(pattern).is_ok_and(|p| p.matches_with(path, options))
        || (wildcard_at(folder).is_none()
            && path
                .strip_prefix(folder)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
}

/// Whether two patterns can name the same file. Errs on the side of "yes".
pub fn patterns_overlap(a: &str, b: &str) -> bool {
    match (wildcard_at(a), wildcard_at(b)) {
        (None, _) => pattern_covers(b, a) || pattern_covers(a, b),
        (_, None) => pattern_covers(a, b) || pattern_covers(b, a),
        (Some(ia), Some(ib)) => {
            let (pa, pb) = (&a[..ia], &b[..ib]);
            let tail = |s: &str| s[s.rfind(['*', '?', ']']).map_or(0, |i| i + 1)..].to_string();
            let (ta, tb) = (tail(a), tail(b));
            (pa.starts_with(pb) || pb.starts_with(pa)) && (ta.ends_with(&tb) || tb.ends_with(&ta))
        }
    }
}

// ── Plans ───────────────────────────────────────────────────────────────

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 24
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        // `main` is the integration branch in the same ref namespace.
        && !id.eq_ignore_ascii_case("main")
}

/// Check specs against each other and the `existing` tasks, normalizing files.
fn check_specs(specs: &mut [TaskSpec], existing: &[Task], max: usize) -> Result<()> {
    ensure!(!specs.is_empty(), "a plan needs at least one task");
    ensure!(
        specs.len() + existing.len() <= max,
        "too many tasks: {} (limit {max}); merge small ones",
        specs.len() + existing.len()
    );
    let mut graph: HashMap<String, Vec<String>> = existing
        .iter()
        .map(|t| {
            let deps = t.deps.iter().map(|d| d.to_ascii_lowercase()).collect();
            (t.id.to_ascii_lowercase(), deps)
        })
        .collect();
    for spec in specs.iter_mut() {
        ensure!(
            valid_id(&spec.id),
            "bad task id '{}': use letters, digits, '-' or '_' (max 24), and not 'main'",
            spec.id
        );
        ensure!(
            !spec.title.trim().is_empty(),
            "task {} needs a title",
            spec.id
        );
        ensure!(
            (1..=5).contains(&spec.difficulty),
            "task {}: difficulty must be 1-5",
            spec.id
        );
        ensure!(
            !spec.files.is_empty(),
            "task {}: list the files or folders it will touch in 'files'",
            spec.id
        );
        ensure!(
            spec.prefer.is_empty() || spec.prefer == "any" || Slot::parse(&spec.prefer).is_some(),
            "task {}: prefer must be 'a', 'b' or 'any'",
            spec.id
        );
        for file in spec.files.iter_mut() {
            *file = normalize_pattern(file)?;
        }
        let deps = spec.deps.iter().map(|d| d.to_ascii_lowercase()).collect();
        ensure!(
            graph.insert(spec.id.to_ascii_lowercase(), deps).is_none(),
            "duplicate task id '{}'",
            spec.id
        );
    }
    for (id, deps) in &graph {
        for dep in deps {
            ensure!(
                graph.contains_key(dep),
                "task {id} depends on unknown task '{dep}'"
            );
        }
    }
    ensure!(!has_cycle(&graph), "task dependencies form a cycle");
    Ok(())
}

fn has_cycle(graph: &HashMap<String, Vec<String>>) -> bool {
    let mut settled: HashSet<&str> = HashSet::new();
    loop {
        let before = settled.len();
        for (id, deps) in graph {
            if deps.iter().all(|d| settled.contains(d.as_str())) {
                settled.insert(id);
            }
        }
        if settled.len() == before {
            return settled.len() < graph.len();
        }
    }
}

fn require_reason(text: &str, what: &str) -> Result<()> {
    ensure!(
        text.trim().chars().count() >= MIN_REASON,
        "{what} (at least {MIN_REASON} characters)"
    );
    Ok(())
}

/// Who drafts the first plan. Derived from the run id so neither peer picks;
/// drafts then alternate, which also gives the other peer the last draft.
pub fn first_drafter(run: &Run) -> Slot {
    if Sha256::digest(run.id.as_bytes())[0].is_multiple_of(2) {
        Slot::A
    } else {
        Slot::B
    }
}

fn drafter(run: &Run, version: i64) -> Slot {
    let first = first_drafter(run);
    if version % 2 == 1 {
        first
    } else {
        first.other()
    }
}

// ── Scheduling ──────────────────────────────────────────────────────────

fn find<'a>(tasks: &'a [Task], id: &str) -> Option<&'a Task> {
    tasks.iter().find(|t| t.id.eq_ignore_ascii_case(id))
}

fn deps_ready(task: &Task, tasks: &[Task]) -> bool {
    task.deps.iter().all(|dep| {
        find(tasks, dep)
            .is_none_or(|d| matches!(d.status, TaskStatus::Merged | TaskStatus::Dropped))
    })
}

/// Difficulty of the longest chain of unfinished work that starts at `task`.
fn critical_path(task: &Task, tasks: &[Task]) -> i64 {
    task.difficulty
        + tasks
            .iter()
            .filter(|t| t.deps.iter().any(|d| d.eq_ignore_ascii_case(&task.id)))
            .filter(|t| t.status != TaskStatus::Dropped)
            .map(|t| critical_path(t, tasks))
            .max()
            .unwrap_or(0)
}

fn load(tasks: &[Task], slot: Slot) -> i64 {
    tasks
        .iter()
        .filter(|t| {
            t.owner == Some(slot) && (t.status.is_active() || t.status == TaskStatus::Merged)
        })
        .map(|t| t.difficulty)
        .sum()
}

/// Best task for `slot` right now: unblocks the most work, balances the load,
/// honours the plan's preference as a hint, never collides with active files.
fn pick<'a>(tasks: &'a [Task], held: &[Reservation], slot: Slot) -> Option<&'a Task> {
    let ahead = load(tasks, slot) > load(tasks, slot.other());
    tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Todo && t.refused_by != Some(slot))
        .filter(|t| deps_ready(t, tasks))
        .filter(|t| {
            !held
                .iter()
                .any(|r| t.files.iter().any(|f| patterns_overlap(f, &r.pattern)))
        })
        .enumerate()
        .max_by_key(|(order, t)| {
            let hint = match t.prefer {
                Some(p) if p == slot => 4,
                Some(_) => -4,
                None => 0,
            };
            let balance = if ahead { -t.difficulty } else { t.difficulty };
            // Earlier tasks win ties.
            (
                2 * critical_path(t, tasks) + hint + balance,
                std::cmp::Reverse(*order),
            )
        })
        .map(|(_, t)| t)
}

/// What `slot` has to do now. Reads only.
pub fn duty(store: &Store, run: &Run, slot: Slot) -> Result<Duty> {
    match run.status {
        RunStatus::Active => {}
        RunStatus::Done => return Ok(Duty::Done),
        RunStatus::Paused | RunStatus::Stopped => return Ok(Duty::Paused(run.status_note.clone())),
    }
    let peer = slot.other();
    match run.phase {
        Phase::Done => Ok(Duty::Done),
        Phase::Analysis => Ok(if store.agent(&run.id, slot)?.analysis.is_none() {
            Duty::Analyze
        } else {
            Duty::Wait(format!("{peer} is still writing its independent analysis"))
        }),
        Phase::Debate => {
            let version = store.proposals(&run.id)?.last().map_or(0, |p| p.version);
            Ok(if version == 0 {
                if drafter(run, 1) == slot {
                    Duty::Draft { version: 1 }
                } else {
                    Duty::Wait(format!("{peer} is drafting plan v1"))
                }
            } else if drafter(run, version) == slot {
                Duty::Wait(format!("{peer} is judging your plan v{version}"))
            } else {
                Duty::Vote {
                    version,
                    last: version >= run.config.max_debate_rounds,
                }
            })
        }
        Phase::Work => {
            let tasks = store.tasks(&run.id)?;
            let mine = |status| move |t: &&Task| t.owner == Some(slot) && t.status == status;
            if let Some(t) = tasks
                .iter()
                .find(|t| t.owner == Some(peer) && t.status == TaskStatus::Review)
            {
                return Ok(Duty::Review(t.id.clone()));
            }
            if let Some(t) = tasks.iter().find(mine(TaskStatus::Doing)) {
                return Ok(Duty::Continue(t.id.clone()));
            }
            if let Some(t) = tasks.iter().find(mine(TaskStatus::Changes)) {
                return Ok(Duty::Fix(t.id.clone()));
            }
            if tasks.iter().filter(mine(TaskStatus::Review)).count() >= MAX_IN_REVIEW {
                return Ok(Duty::Wait(format!("{peer} has your tasks to review")));
            }
            if let Some(t) = pick(&tasks, &store.reservations(&run.id)?, slot) {
                return Ok(Duty::Claim(t.id.clone()));
            }
            Ok(Duty::Wait(format!(
                "nothing is ready for you: {peer} holds what the remaining tasks need"
            )))
        }
        Phase::Verify => {
            let done = store.agent(&run.id, slot)?.finish_sha.as_deref() == Some(&run.head_sha);
            Ok(if done {
                Duty::Wait(format!("{peer} is verifying the result"))
            } else {
                Duty::Verify
            })
        }
    }
}

// ── Moves ───────────────────────────────────────────────────────────────

fn ensure_phase(run: &Run, allowed: &[Phase]) -> Result<()> {
    match run.status {
        RunStatus::Active => {}
        RunStatus::Paused => bail!("the run is paused: {}", run.status_note),
        RunStatus::Done | RunStatus::Stopped => {
            bail!("the run is {}; nothing left to do", run.status.as_str())
        }
    }
    ensure!(
        allowed.contains(&run.phase),
        "not possible in the {} phase. Run `claude-duo next`.",
        run.phase.as_str()
    );
    Ok(())
}

fn progress(store: &Store, run: &Run, author: Slot, text: String) -> Result<()> {
    store.log(&run.id, author.key(), "progress", &text)
}

pub fn submit_analysis(store: &Store, id: &str, slot: Slot, text: &str) -> Result<()> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Analysis])?;
        ensure!(
            text.trim().chars().count() >= 80,
            "that is too short for an analysis: cover approach, risks and a task split"
        );
        ensure!(
            store.agent(id, slot)?.analysis.is_none(),
            "your analysis is already in"
        );
        store.set_analysis(id, slot, text.trim())?;
        progress(
            store,
            &run,
            slot,
            "submitted its independent analysis".into(),
        )?;
        if store.agent(id, slot.other())?.analysis.is_some() {
            store.set_phase(id, Phase::Debate)?;
        }
        Ok(())
    })
}

/// Propose the first plan, or answer the pending one with a counter-plan.
pub fn propose(store: &Store, id: &str, slot: Slot, mut plan: Plan) -> Result<i64> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Debate])?;
        let last = store.proposals(id)?.pop();
        let version = last.as_ref().map_or(1, |p| p.version + 1);
        ensure!(
            drafter(&run, version) == slot,
            "it is not your turn to draft: {} has it",
            slot.other()
        );
        ensure!(
            version <= run.config.max_debate_rounds,
            "the debate reached its limit of {} plans: `approve` this one, or `object` to put your dissent on record",
            run.config.max_debate_rounds
        );
        check_specs(&mut plan.tasks, &[], run.config.max_tasks)?;
        ensure!(
            !plan.checks.is_empty()
                || !run.config.checks.is_empty()
                || plan.no_checks_reason.trim().chars().count() >= MIN_REASON,
            "'checks' is empty: list the commands that prove the work (tests, build, lint), or explain in 'no_checks_reason' why none can exist"
        );
        if let Some(previous) = &last {
            ensure!(
                plan.objections.iter().any(|o| !o.trim().is_empty()),
                "a counter-plan must say in 'objections' what is wrong with v{}",
                previous.version
            );
            store.set_verdict(id, previous.version, "countered", &plan.objections.join("; "))?;
        }
        store.add_proposal(id, version, slot, &serde_json::to_string(&plan)?)?;
        progress(
            store,
            &run,
            slot,
            format!("proposed plan v{version} ({} tasks)", plan.tasks.len()),
        )?;
        Ok(version)
    })
}

/// Accept the peer's pending plan. With `dissent` (only on the last round) it
/// is adopted all the same and the objection stays on record.
pub fn accept_plan(store: &Store, id: &str, slot: Slot, reason: &str, dissent: bool) -> Result<()> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Debate])?;
        let Some(last) = store.proposals(id)?.pop() else {
            bail!("there is no plan to judge yet");
        };
        ensure!(
            last.author != slot,
            "you cannot judge your own plan; {} has to",
            slot.other()
        );
        ensure!(
            !dissent || last.version >= run.config.max_debate_rounds,
            "an objection needs an alternative: send a counter-plan with `claude-duo propose`"
        );
        require_reason(reason, "say what you checked and why you decided so")?;
        let plan: Plan = serde_json::from_str(&last.body)?;
        let verdict = if dissent { "adopted" } else { "approved" };
        store.set_verdict(id, last.version, verdict, reason.trim())?;

        let mut config = run.config.clone();
        for (own, new) in [
            (&mut config.checks, &plan.checks),
            (&mut config.setup, &plan.setup),
        ] {
            for command in new {
                if !own.contains(command) {
                    own.push(command.clone());
                }
            }
        }
        config.no_checks_reason = plan.no_checks_reason.clone();
        store.set_config(id, &config)?;
        for decision in &plan.decisions {
            store.add_note(id, "plan", decision)?;
        }
        if dissent {
            store.add_note(
                id,
                slot.key(),
                &format!("Dissent on plan v{}: {}", last.version, reason.trim()),
            )?;
        }
        for spec in &plan.tasks {
            store.insert_task(id, spec, last.author)?;
        }
        store.set_phase(id, Phase::Work)?;
        progress(
            store,
            &run,
            slot,
            if dissent {
                format!(
                    "adopted plan v{} under dissent (debate limit)",
                    last.version
                )
            } else {
                format!("approved plan v{}: {}", last.version, reason.trim())
            },
        )?;
        settle(store, id)
    })
}

/// Take a task. Its files stay reserved until it is merged or handed back.
pub fn claim(store: &Store, id: &str, slot: Slot, task: &str) -> Result<Task> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Work])?;
        // Re-decide under the lock: the peer may have moved meanwhile.
        ensure!(
            duty(store, &run, slot)? == Duty::Claim(task.to_string()),
            "{task} is no longer the task to take. Run `claude-duo next` again."
        );
        let mut task = store.task(id, task)?;
        task.status = TaskStatus::Doing;
        task.owner = Some(slot);
        store.save_task(id, &task)?;
        for file in &task.files {
            store.reserve(id, slot, &task.id, file)?;
        }
        progress(
            store,
            &run,
            slot,
            format!("took {} ({})", task.id, task.title),
        )?;
        Ok(task)
    })
}

/// Undo a claim whose git work could not start.
pub fn unclaim(store: &Store, id: &str, task: &str) -> Result<()> {
    store.tx(|| {
        let mut task = store.task(id, task)?;
        task.status = TaskStatus::Todo;
        task.owner = None;
        store.release(id, &task.id)?;
        store.save_task(id, &task)
    })
}

fn owned(store: &Store, id: &str, slot: Slot, task: &str) -> Result<Task> {
    let task = store.task(id, task)?;
    ensure!(
        task.owner == Some(slot) && matches!(task.status, TaskStatus::Doing | TaskStatus::Changes),
        "{} is not in your hands (status {}, owner {})",
        task.id,
        task.status.as_str(),
        task.owner.map_or("nobody".into(), |o| o.to_string())
    );
    Ok(task)
}

/// The owner says the task is ready; the peer has to review `sha`.
pub fn submitted(
    store: &Store,
    id: &str,
    slot: Slot,
    task: &str,
    sha: &str,
    tree: &str,
    summary: &str,
) -> Result<()> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Work])?;
        let mut task = owned(store, id, slot, task)?;
        task.status = TaskStatus::Review;
        task.sha = sha.into();
        task.tested_tree = tree.into();
        task.summary = summary.trim().into();
        store.save_task(id, &task)?;
        progress(
            store,
            &run,
            slot,
            format!("submitted {} for review", task.id),
        )
    })
}

/// Check that `slot` may judge `task` now.
pub fn reviewable(store: &Store, id: &str, slot: Slot, task: &str) -> Result<Task> {
    let run = store.run(id)?;
    ensure_phase(&run, &[Phase::Work])?;
    let task = store.task(id, task)?;
    ensure!(
        task.owner != Some(slot),
        "you cannot review your own work: {} has to review {}",
        slot.other(),
        task.id
    );
    ensure!(
        task.status == TaskStatus::Review,
        "{} is not waiting for review (status {})",
        task.id,
        task.status.as_str()
    );
    Ok(task)
}

/// The reviewer (or a failed merge) sends the task back. Past the round limit
/// the reviewer takes it over; past that, the task is blocked.
pub fn send_back(store: &Store, id: &str, slot: Slot, task: &str, feedback: &str) -> Result<Task> {
    store.tx(|| {
        let run = store.run(id)?;
        let mut task = reviewable(store, id, slot, task)?;
        require_reason(feedback, "say exactly what has to change")?;
        task.feedback = feedback.trim().into();
        task.rounds += 1;
        let text = if task.rounds < run.config.max_review_rounds {
            task.status = TaskStatus::Changes;
            format!("asked for changes on {} (round {})", task.id, task.rounds)
        } else if task.handoffs == 0 {
            task.status = TaskStatus::Changes;
            task.owner = Some(slot);
            task.handoffs += 1;
            task.rounds = 0;
            store.release(id, &task.id)?;
            for file in &task.files {
                store.reserve(id, slot, &task.id, file)?;
            }
            format!(
                "takes over {} after {} review rounds",
                task.id, run.config.max_review_rounds
            )
        } else {
            task.status = TaskStatus::Blocked;
            task.note = format!("no agreement after two owners: {}", task.feedback);
            store.release(id, &task.id)?;
            format!("{} is blocked: no agreement after two owners", task.id)
        };
        store.save_task(id, &task)?;
        progress(store, &run, slot, text)?;
        settle(store, id)?;
        Ok(task)
    })
}

/// The approved task is on the integration branch, now at `head`.
pub fn merged(
    store: &Store,
    id: &str,
    slot: Slot,
    task: &str,
    head: &str,
    review: &str,
) -> Result<()> {
    store.tx(|| {
        let run = store.run(id)?;
        let mut task = reviewable(store, id, slot, task)?;
        task.status = TaskStatus::Merged;
        task.reviewed_by = Some(slot);
        task.feedback = review.trim().into();
        store.save_task(id, &task)?;
        store.release(id, &task.id)?;
        store.set_head(id, head)?;
        progress(
            store,
            &run,
            slot,
            format!("approved and merged {}", task.id),
        )?;
        settle(store, id)
    })
}

/// Hand a task back. The peer gets it next; if both refuse, it is blocked.
pub fn give_up(store: &Store, id: &str, slot: Slot, task: &str, reason: &str) -> Result<()> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Work])?;
        let mut task = owned(store, id, slot, task)?;
        require_reason(reason, "say why, and what you learned")?;
        store.release(id, &task.id)?;
        task.owner = None;
        task.note = format!("{slot}: {}", reason.trim());
        let text = if task.refused_by == Some(slot.other()) {
            task.status = TaskStatus::Blocked;
            format!("{} is blocked: both peers handed it back", task.id)
        } else {
            task.status = TaskStatus::Todo;
            task.refused_by = Some(slot);
            format!("handed back {}: {}", task.id, reason.trim())
        };
        store.save_task(id, &task)?;
        progress(store, &run, slot, text)?;
        settle(store, id)
    })
}

/// Postpone a started task until another one (which holds its files) lands.
pub fn defer(store: &Store, id: &str, slot: Slot, task: &str, until: &str) -> Result<()> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Work])?;
        let mut task = owned(store, id, slot, task)?;
        let until = store.task(id, until)?;
        ensure!(
            until.status.is_active() && until.id != task.id,
            "{} is not in progress, so there is nothing to wait for",
            until.id
        );
        ensure!(
            !task.deps.iter().any(|d| d.eq_ignore_ascii_case(&until.id)),
            "{} already depends on {}",
            task.id,
            until.id
        );
        task.deps.push(until.id.clone());
        let mut graph: HashMap<String, Vec<String>> = HashMap::new();
        for t in store.tasks(id)? {
            let deps = if t.id == task.id { &task.deps } else { &t.deps };
            graph.insert(
                t.id.to_ascii_lowercase(),
                deps.iter().map(|d| d.to_ascii_lowercase()).collect(),
            );
        }
        ensure!(
            !has_cycle(&graph),
            "{} already waits for {}, directly or not",
            until.id,
            task.id
        );
        task.status = TaskStatus::Todo;
        task.owner = None;
        store.release(id, &task.id)?;
        store.save_task(id, &task)?;
        progress(
            store,
            &run,
            slot,
            format!("deferred {} until {} is merged", task.id, until.id),
        )
    })
}

/// Free what an unreachable agent was working on. Submitted tasks stay.
pub fn release_agent(store: &Store, id: &str, slot: Slot) -> Result<Vec<String>> {
    store.tx(|| {
        let run = store.run(id)?;
        let mut freed = Vec::new();
        for mut task in store.tasks(id)? {
            if task.owner == Some(slot)
                && matches!(task.status, TaskStatus::Doing | TaskStatus::Changes)
            {
                task.status = TaskStatus::Todo;
                task.owner = None;
                task.note = format!("{slot} became unreachable; its work so far is on the branch");
                store.release(id, &task.id)?;
                store.save_task(id, &task)?;
                freed.push(task.id);
            }
        }
        if !freed.is_empty() {
            progress(
                store,
                &run,
                slot,
                format!("is unreachable; released {}", freed.join(", ")),
            )?;
        }
        Ok(freed)
    })
}

/// Either peer may extend the plan while working or verifying.
pub fn add_tasks(
    store: &Store,
    id: &str,
    slot: Slot,
    mut specs: Vec<TaskSpec>,
) -> Result<Vec<String>> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Work, Phase::Verify])?;
        ensure!(
            run.phase == Phase::Work || run.verify_rounds < run.config.max_verify_rounds,
            "the limit of {} verification rounds is reached: finish, and list what is missing in the note",
            run.config.max_verify_rounds
        );
        let existing = store.tasks(id)?;
        let mut number = existing.len();
        for spec in specs.iter_mut().filter(|s| s.id.is_empty()) {
            number += 1;
            while find(&existing, &format!("T{number}")).is_some() {
                number += 1;
            }
            spec.id = format!("T{number}");
        }
        check_specs(&mut specs, &existing, run.config.max_tasks)?;
        for spec in &specs {
            store.insert_task(id, spec, slot)?;
        }
        let ids: Vec<String> = specs.iter().map(|s| s.id.clone()).collect();
        let titles: Vec<String> = specs.iter().map(|s| format!("{} ({})", s.id, s.title)).collect();
        progress(store, &run, slot, format!("added {}", titles.join(", ")))?;
        store.set_phase(id, Phase::Work)?;
        settle(store, id)?;
        Ok(ids)
    })
}

/// Remove a task nobody started. The peer may restore it once, for good.
pub fn drop_task(store: &Store, id: &str, slot: Slot, task: &str, reason: &str) -> Result<()> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Work])?;
        let mut task = store.task(id, task)?;
        ensure!(
            task.status == TaskStatus::Todo,
            "only a task nobody started can be dropped ({} is {})",
            task.id,
            task.status.as_str()
        );
        ensure!(
            !task.restored,
            "{} already restored {}; it stays",
            slot.other(),
            task.id
        );
        require_reason(reason, "say why it is not needed")?;
        task.status = TaskStatus::Dropped;
        task.owner = Some(slot);
        task.note = format!("{slot}: {}", reason.trim());
        store.save_task(id, &task)?;
        progress(
            store,
            &run,
            slot,
            format!("dropped {}: {}", task.id, reason.trim()),
        )?;
        settle(store, id)
    })
}

pub fn restore_task(store: &Store, id: &str, slot: Slot, task: &str) -> Result<()> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Work, Phase::Verify])?;
        let mut task = store.task(id, task)?;
        ensure!(
            task.status == TaskStatus::Dropped,
            "{} is not dropped",
            task.id
        );
        task.status = TaskStatus::Todo;
        task.owner = None;
        task.restored = true;
        store.save_task(id, &task)?;
        store.set_phase(id, Phase::Work)?;
        progress(store, &run, slot, format!("restored {}", task.id))
    })
}

/// Sign off the integrated result. The run ends when both signed `head_sha`.
pub fn finish(store: &Store, id: &str, slot: Slot, note: &str) -> Result<bool> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Verify])?;
        require_reason(
            note,
            "say how you verified the result against the objective",
        )?;
        store.set_finish(id, slot, Some(&run.head_sha), note.trim())?;
        progress(
            store,
            &run,
            slot,
            format!("signed off the result: {}", note.trim()),
        )?;
        let both = store.agent(id, slot.other())?.finish_sha.as_deref() == Some(&run.head_sha);
        if both {
            store.set_phase(id, Phase::Done)?;
            store.set_status(id, RunStatus::Done, "both peers signed off")?;
        }
        Ok(both)
    })
}

/// Reserve extra files for the task in hand.
pub fn reserve(store: &Store, id: &str, slot: Slot, pattern: &str) -> Result<String> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Work])?;
        let pattern = normalize_pattern(pattern)?;
        let tasks = store.tasks(id)?;
        let Some(task) = tasks
            .iter()
            .find(|t| t.owner == Some(slot) && t.status == TaskStatus::Doing)
            .or_else(|| {
                tasks
                    .iter()
                    .find(|t| t.owner == Some(slot) && t.status == TaskStatus::Changes)
            })
        else {
            bail!("you have no task in progress. Run `claude-duo next` to get one.");
        };
        let held = store.reservations(id)?;
        if let Some(r) = held
            .iter()
            .find(|r| r.slot != slot && patterns_overlap(&r.pattern, &pattern))
        {
            bail!(
                "{pattern} is reserved by {} for {} ({}). Do the rest first; if you cannot go on without it, run `claude-duo defer {} --until {}`.",
                r.slot, r.task, r.pattern, task.id, r.task
            );
        }
        let covered = held.iter().any(|r| {
            r.task == task.id && (r.pattern == pattern || pattern_covers(&r.pattern, &pattern))
        });
        if !covered {
            store.reserve(id, slot, &task.id, &pattern)?;
        }
        Ok(task.id.clone())
    })
}

/// Rate limit for chat: no repeats, and only `chat_budget` messages per agent
/// until the board moves again.
pub fn spend_chat(store: &Store, id: &str, slot: Slot, text: &str) -> Result<()> {
    store.tx(|| {
        let run = store.run(id)?;
        ensure_phase(&run, &[Phase::Debate, Phase::Work, Phase::Verify])?;
        let text = text.trim();
        ensure!(!text.is_empty(), "empty message");
        ensure!(
            text.chars().count() <= 4000,
            "message too long: put it in a file or a `note` and point to it"
        );
        let (moved, _) = store.last_progress(id)?;
        let mine: Vec<LogEntry> = store
            .log_since(id, 0)?
            .into_iter()
            .filter(|e| e.kind == "chat" && e.author == slot.key())
            .collect();
        ensure!(
            !mine.iter().rev().take(10).any(|e| e.text == text),
            "you already sent exactly that. Move on: `claude-duo next`."
        );
        ensure!(
            (mine.iter().filter(|e| e.id > moved).count() as i64) < run.config.chat_budget,
            "chat budget spent: {} messages without the board moving. Decide and act: `claude-duo next`.",
            run.config.chat_budget
        );
        store.log(id, slot.key(), "chat", text)
    })
}

/// Consequences of a move: blocked dependencies spread, and once nothing is
/// left to do the run goes to verification.
fn settle(store: &Store, id: &str) -> Result<()> {
    let run = store.run(id)?;
    if run.phase != Phase::Work {
        return Ok(());
    }
    loop {
        let tasks = store.tasks(id)?;
        let stuck = tasks.iter().find_map(|t| {
            (t.status == TaskStatus::Todo)
                .then(|| {
                    t.deps
                        .iter()
                        .find(|d| find(&tasks, d).is_some_and(|d| d.status == TaskStatus::Blocked))
                })
                .flatten()
                .map(|dep| (t.clone(), dep.clone()))
        });
        let Some((mut task, dep)) = stuck else { break };
        task.status = TaskStatus::Blocked;
        task.note = format!("depends on {dep}, which is blocked");
        store.save_task(id, &task)?;
    }
    let open = store
        .tasks(id)?
        .iter()
        .any(|t| t.status == TaskStatus::Todo || t.status.is_active());
    if !open {
        for slot in Slot::BOTH {
            store.set_finish(id, slot, None, "")?;
        }
        store.set_phase(id, Phase::Verify)?;
        store.bump_verify_rounds(id)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
