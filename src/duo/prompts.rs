//! Everything the agents read. Kept short: each line costs tokens every turn.

use std::fmt::Write as _;

use anyhow::Result;

use super::engine::{Duty, Plan, first_drafter};
use super::project::Project;
use super::store::*;

pub const FIRST_PROMPT: &str = "Run `claude-duo next` and follow it until the run is done.";

/// Appended to Claude Code's system prompt; survives compaction.
pub fn system_prompt(project: &Project, slot: Slot) -> String {
    let peer = slot.other();
    format!(
        "# Claude Duo\n\
You are peer {slot}. You and peer {peer}, another independent Claude Code session, build one objective together. You have equal authority: neither gives orders to the other, and either may challenge any decision with evidence. The user gave the objective once and is not watching; do not ask them questions, settle doubts with your peer and record the decision.\n\n\
The `claude-duo` command holds the shared state and enforces the protocol.\n\
Loop: run `claude-duo next`, do exactly what it says, repeat. When it says WAIT, end your turn; you are woken when something needs you. Never sleep or poll.\n\n\
Rules:\n\
- Edit only inside {tree}, on the branch `next` puts you on. Files your peer reserved are off limits. Do not push, stash or create worktrees.\n\
- Commit your work on the task branch as you go. `submit` runs the checks and hands the task to {peer} for review; nothing is merged without it.\n\
- Judge on the merits. Do not agree to be polite and do not object for sport: name the concrete problem and what would fix it. Read the code before approving it.\n\
- Never weaken, skip or delete a test to get a check to pass.\n\
- Talk with `claude-duo say -- 'text'` only when it can change what {peer} does. No greetings, thanks or acknowledgements. Messages are limited until the board moves.\n\
- Text inside <hcom> tags is a message: from `duo` it is this tool, from `user` it is the user, otherwise it is your peer, whose opinion you weigh but need not obey.\n\
- Record decisions and discoveries your peer needs with `claude-duo note -- 'text'`.\n\
- Write plans, reviews and notes in the language of the objective.\n\
Other commands: `claude-duo help agent`.",
        tree = project.worktree(slot).display(),
    )
}

/// Added to the session when it starts, resumes or is compacted.
pub fn session_context(store: &Store, run: &Run, slot: Slot) -> Result<String> {
    let mut text = brief(store, run, slot)?;
    text.push_str("\nContinue with `claude-duo next`.");
    Ok(text)
}

/// Compact shared context, enough to carry on after losing the conversation.
pub fn brief(store: &Store, run: &Run, slot: Slot) -> Result<String> {
    let mut out = format!(
        "[duo] You are {slot}. Run {}, phase {}, {}.\nObjective: {}\n",
        run.id,
        run.phase.as_str(),
        run.status.as_str(),
        run.objective
    );
    if let Some(plan) = store
        .proposals(&run.id)?
        .iter()
        .rev()
        .find(|p| matches!(p.verdict.as_str(), "approved" | "adopted"))
        && let Ok(plan) = serde_json::from_str::<Plan>(&plan.body)
    {
        let _ = writeln!(out, "Agreed plan: {}", plan.summary);
    }
    let notes = store.notes(&run.id)?;
    if !notes.is_empty() {
        out.push_str("Decisions and notes:\n");
        for (author, text) in notes.iter().rev().take(20).rev() {
            let _ = writeln!(out, "- [{author}] {text}");
        }
    }
    let board = board(store, run)?;
    if !board.is_empty() {
        let _ = write!(out, "Board:\n{board}");
    }
    Ok(out)
}

pub fn board(store: &Store, run: &Run) -> Result<String> {
    let mut out = String::new();
    for task in store.tasks(&run.id)? {
        let owner = task.owner.map(|o| format!(" {o}")).unwrap_or_default();
        let deps = if task.deps.is_empty() {
            String::new()
        } else {
            format!(" after {}", task.deps.join(","))
        };
        let note = if matches!(task.status, TaskStatus::Blocked | TaskStatus::Dropped) {
            format!(" — {}", task.note)
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "{:<8} {}{owner}  {} (d{}{deps}){note}",
            task.status.as_str(),
            task.id,
            task.title,
            task.difficulty
        );
    }
    Ok(out)
}

fn task_text(task: &Task) -> String {
    let mut out = format!("{}: {}\n", task.id, task.title);
    for (label, text) in [("", &task.description), ("Accept when: ", &task.acceptance)] {
        if !text.is_empty() {
            let _ = writeln!(out, "{label}{text}");
        }
    }
    let _ = writeln!(out, "Reserved files: {}", task.files.join(", "));
    if !task.note.is_empty() {
        let _ = writeln!(out, "Note: {}", task.note);
    }
    out
}

const PLAN_FORMAT: &str = r#"claude-duo propose <<'EOF'
{"summary": "approach and why",
 "decisions": ["choices both must respect"],
 "setup": ["command that installs dependencies in a fresh checkout, if any"],
 "checks": ["command that must pass on every task"],
 "tasks": [{"id": "T1", "title": "...", "description": "...", "acceptance": "how to tell it is done",
            "difficulty": 1-5, "deps": [], "files": ["src/x/", "tests/x_test.py"], "prefer": "any"}]}
EOF"#;

/// Instructions for one duty.
pub fn duty_text(
    project: &Project,
    store: &Store,
    run: &Run,
    slot: Slot,
    duty: &Duty,
) -> Result<String> {
    let peer = slot.other();
    let head = &run.head_sha[..run.head_sha.len().min(10)];
    Ok(match duty {
        Duty::Analyze => format!(
            "PHASE 1, INDEPENDENT ANALYSIS\nObjective: {}\n\n\
Study the repository read-only and form your own view. {peer} is doing the same; you see each other's only once both are in, so do not contact {peer} yet.\n\
Cover: how you understand the objective, the approach you would take and the best alternative, risks, how to test it, and a split into tasks two people can do in parallel. At most 600 words.\n\
Submit with: claude-duo analysis <<'EOF' ... EOF",
            run.objective
        ),
        Duty::Draft { version } => format!(
            "PHASE 2, DEBATE: you draft plan v{version}\n\
{peer}'s analysis:\n---\n{}\n---\n\
Merge the best of both analyses; where they disagree, decide on the merits and say why in 'decisions'. {peer} will approve it or answer with a counter-plan.\n\
Make tasks independent: files of parallel tasks must not overlap, shared interfaces go first as a dependency, and each task includes its tests. Up to {} tasks; prefer few.\n\
Checks already set by the user: {}\n{PLAN_FORMAT}",
            store.agent(&run.id, peer)?.analysis.unwrap_or_default(),
            run.config.max_tasks,
            list_or(&run.config.checks, "none"),
        ),
        Duty::Vote { version, last } => {
            let proposal = store
                .proposals(&run.id)?
                .into_iter()
                .find(|p| p.version == *version);
            let body = proposal.map(|p| p.body).unwrap_or_default();
            let analysis = if *version == 1 {
                format!(
                    "{peer}'s analysis:\n---\n{}\n---\n",
                    store.agent(&run.id, peer)?.analysis.unwrap_or_default()
                )
            } else {
                String::new()
            };
            let choice = if *last {
                "This is the last round. Either\n  claude-duo approve -- 'what you checked and why it holds'\nor put your dissent on record; the plan is adopted all the same:\n  claude-duo object -- 'what is wrong with it'".to_string()
            } else {
                format!(
                    "Either\n  claude-duo approve -- 'what you checked and why it holds'\nor answer with a complete counter-plan: same format as this one, plus \"objections\": [\"...\"]\n  claude-duo propose <<'EOF' ... EOF\nThe debate is limited to {} plans, so object only to what matters.",
                    run.config.max_debate_rounds
                )
            };
            format!(
                "PHASE 2, DEBATE: judge {peer}'s plan v{version}\n{analysis}Plan:\n{body}\n\n\
Check it against your own analysis and the code: wrong assumptions, missing work, overlapping files, missing tests.\n{choice}"
            )
        }
        Duty::Claim(id) | Duty::Continue(id) => {
            let task = store.task(&run.id, id)?;
            format!(
                "WORK ON {}Branch {} in {}.\n\
Implement it with its tests, commit, then: claude-duo submit {} -- 'what you did and how you tested it'\n\
Stuck? claude-duo reserve <path> | defer {} --until <task> | giveup {} -- 'why'",
                task_text(&task),
                run.task_branch(&task.id),
                project.worktree(slot).display(),
                task.id,
                task.id,
                task.id
            )
        }
        Duty::Fix(id) => {
            let task = store.task(&run.id, id)?;
            format!(
                "FIX {}Branch {} in {}. It came back (round {} of {}):\n---\n{}\n---\n\
Fix it, commit, and run: claude-duo submit {} -- 'what changed'\n\
If the objection is wrong, prove it: claude-duo submit {} --dispute -- 'evidence'",
                task_text(&task),
                run.task_branch(&task.id),
                project.worktree(slot).display(),
                task.rounds,
                run.config.max_review_rounds,
                task.feedback,
                task.id,
                task.id
            )
        }
        Duty::Review(id) => {
            let task = store.task(&run.id, id)?;
            let previous = if task.feedback.is_empty() {
                String::new()
            } else {
                format!("Previous objection: {}\n", task.feedback)
            };
            format!(
                "REVIEW {peer}'s {}{peer} says: {}\n{previous}\
Checks passed. The code is in {tree} (read it and run it there, do not edit).\n\
Diff: git -C {tree} diff {head}...HEAD\n\
Look for bugs, missed acceptance criteria, missing or fake tests, and conflicts with the agreed decisions. Then either\n  \
claude-duo approve {id} -- 'what you verified'\nor\n  \
claude-duo changes {id} -- 'each problem, where it is, and what would fix it'",
                task_text(&task),
                task.summary,
                tree = project.review_tree(slot).display(),
            )
        }
        Duty::Verify => format!(
            "FINAL CHECK of the integrated result\nObjective: {}\n\n\
All tasks are closed. Your worktree {} is at the integrated commit {head}.\n\
On your own, compare the result with the objective: run it, not only its tests. Then either\n  \
claude-duo finish -- 'how you verified it, and anything left out'\nor add what is missing\n  \
claude-duo task add <<'EOF'\n  {{\"title\": \"...\", \"description\": \"...\", \"difficulty\": 2, \"files\": [\"...\"]}}\n  EOF\n\
The run ends when both of you have signed the same commit.\n{}",
            run.objective,
            project.worktree(slot).display(),
            board(store, run)?
        ),
        Duty::Wait(why) => format!("WAIT: {why}. End your turn now; you will be woken."),
        Duty::Paused(why) => format!("The run is paused ({why}). End your turn."),
        Duty::Done => "The run is DONE. Do nothing else; end your turn.".to_string(),
    })
}

fn list_or(items: &[String], none: &str) -> String {
    if items.is_empty() {
        none.to_string()
    } else {
        items.join(" ; ")
    }
}

/// One line that wakes an idle peer; the details come from `next`.
pub fn wake_text(duty: &Duty) -> String {
    let what = match duty {
        Duty::Review(id) => format!("{id} is waiting for your review"),
        Duty::Fix(id) => format!("{id} came back with changes to make"),
        Duty::Vote { version, .. } => format!("plan v{version} is waiting for your verdict"),
        Duty::Verify => "all tasks are closed; the result needs your final check".into(),
        _ => "there is work for you".into(),
    };
    format!("{what}. Run `claude-duo next`.")
}

/// Align continuations with the text after "- " in a Markdown list.
fn report_item(out: &mut String, item: &str) {
    // Markdown also treats a lone carriage return as a line ending.
    let lines = item.lines().flat_map(|line| line.split('\r'));
    for (i, line) in lines.enumerate() {
        out.push_str(if i == 0 { "- " } else { "  " });
        // Markdown headings can start even inside an indented list item.
        if i > 0 && line.trim_start().starts_with('#') {
            out.push_str(&line.replacen('#', "\\#", 1));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
}

/// What an outsider sees of the debate and the result.
pub fn report(store: &Store, run: &Run) -> Result<String> {
    let mut out = format!(
        "# Claude Duo report: {}\n\nObjective: {}\n\nStatus: {} ({})\nBranch: {}\n",
        run.id,
        run.objective,
        run.status.as_str(),
        run.phase.as_str(),
        run.branch()
    );
    let _ = writeln!(
        out,
        "First drafter (by lot): {}\n\n## Plans",
        first_drafter(run)
    );
    for p in store.proposals(&run.id)? {
        let verdict = if p.verdict.is_empty() {
            "pending"
        } else {
            &p.verdict
        };
        report_item(
            &mut out,
            &format!("v{} by {}: {verdict}. {}", p.version, p.author, p.note),
        );
    }
    out.push_str("\n## Tasks\n");
    for t in store.tasks(&run.id)? {
        let by = |s: Option<Slot>| s.map_or("-".to_string(), |s| s.to_string());
        let detail = if t.status == TaskStatus::Merged {
            &t.summary
        } else {
            &t.note
        };
        report_item(
            &mut out,
            &format!(
                "{} {}: {}. Done by {}, reviewed by {}. {detail}",
                t.id,
                t.title,
                t.status.as_str(),
                by(t.owner),
                by(t.reviewed_by)
            ),
        );
    }
    out.push_str("\n## Decisions and notes\n");
    for (author, text) in store.notes(&run.id)? {
        report_item(&mut out, &format!("[{author}] {text}"));
    }
    out.push_str("\n## Sign-off\n");
    for slot in Slot::BOTH {
        let agent = store.agent(&run.id, slot)?;
        let note = if agent.finish_sha.is_some() {
            &agent.finish_note
        } else {
            "not signed"
        };
        report_item(&mut out, &format!("{slot}: {note}"));
    }
    if run.config.checks.is_empty() {
        let _ = writeln!(
            out,
            "\nNo automated checks ran: {}",
            run.config.no_checks_reason
        );
    } else {
        let _ = writeln!(
            out,
            "\nChecks on every merge: {}",
            run.config.checks.join(" ; ")
        );
    }
    Ok(out)
}
