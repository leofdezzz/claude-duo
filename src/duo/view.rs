//! Status for people (text) and for other programs (JSON).

use anyhow::Result;
use serde_json::{Value, json};

use super::engine;
use super::project::Project;
use super::prompts;
use super::store::*;
use super::{accounts, git};

pub fn log_line(entry: &LogEntry) -> String {
    let time = chrono::DateTime::from_timestamp(entry.at as i64, 0)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_default();
    let who = match entry.author.as_str() {
        "a" => "A",
        "b" => "B",
        other => other,
    };
    let text = if entry.kind == "chat" {
        format!("says: {}", entry.text)
    } else if entry.kind == "note" {
        format!("noted: {}", entry.text)
    } else {
        entry.text.clone()
    };
    format!(
        "{time}  {who:<4} {}",
        text.replace('\n', "\n                ")
    )
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub output: u64,
    pub input: u64,
    pub cached: u64,
}

/// Tokens each agent has used in the run. Counts come from the transcripts and
/// are kept per session, so they add up when an agent gets a new one.
pub fn usage(project: &Project, store: &Store, run: &Run) -> Result<[Usage; 2]> {
    let mut all: [Usage; 2] = Default::default();
    let db = project.hcom_db()?;
    for slot in Slot::BOTH {
        let prefix = format!("usage:{}:{}:", run.id, slot.key());
        let name = store.agent(&run.id, slot)?.instance;
        if let Some(path) = db.get_transcript_path(&name).ok().flatten()
            && let Ok(transcript) =
                crate::commands::transcript::get_transcript(&path, "claude", 1, false, None, false)
            && let Some(session) = transcript.usage
        {
            let t = session.tokens;
            let counts = [t.output, t.input + t.cache_write, t.cache_read];
            store.kv_set(&format!("{prefix}{path}"), &serde_json::to_string(&counts)?)?;
        }
        for value in store.kv_with_prefix(&prefix)? {
            let [output, input, cached]: [u64; 3] = serde_json::from_str(&value)?;
            let total = &mut all[slot as usize];
            total.output += output;
            total.input += input;
            total.cached += cached;
        }
    }
    Ok(all)
}

/// Count what the sessions have used before they are closed.
pub fn record_usage(project: &Project, store: &Store, run: &Run) {
    if let Err(error) = usage(project, store, run) {
        crate::log::log_warn("duo", "usage", &format!("{error:#}"));
    }
}

struct Session {
    state: String,
    context: String,
    pid: Option<i64>,
}

fn session(project: &Project, name: &str) -> Session {
    let row = project
        .hcom_db()
        .ok()
        .and_then(|db| db.get_instance_full(name).ok().flatten());
    match row {
        Some(row) => Session {
            state: row.status,
            context: row.status_context,
            pid: row.pid,
        },
        None => Session {
            state: "offline".into(),
            context: String::new(),
            pid: None,
        },
    }
}

pub fn status_json(project: &Project, store: &Store, run: &Run) -> Result<Value> {
    let usage = usage(project, store, run)?;
    let mut agents = Vec::new();
    for slot in Slot::BOTH {
        let agent = store.agent(&run.id, slot)?;
        let session = session(project, &agent.instance);
        agents.push(json!({
            "slot": slot.key(),
            "instance": agent.instance,
            "state": session.state,
            "context": session.context,
            "pid": session.pid,
            "duty": engine::duty(store, run, slot)?.key(),
            "restarts": agent.restarts,
            "signed_off": agent.finish_sha.as_deref() == Some(&run.head_sha),
            "tokens": {
                "output": usage[slot as usize].output,
                "input": usage[slot as usize].input,
                "cached": usage[slot as usize].cached,
            },
        }));
    }
    let tasks: Vec<Value> = store
        .tasks(&run.id)?
        .iter()
        .map(|t| {
            json!({
                "id": t.id, "title": t.title, "status": t.status.as_str(),
                "difficulty": t.difficulty, "deps": t.deps, "files": t.files,
                "owner": t.owner.map(Slot::key), "reviewer": t.reviewed_by.map(Slot::key),
                "rounds": t.rounds, "summary": t.summary, "note": t.note,
            })
        })
        .collect();
    let log: Vec<Value> = store
        .log_since(&run.id, 0)?
        .iter()
        .rev()
        .take(50)
        .rev()
        .map(
            |e| json!({"id": e.id, "at": e.at, "author": e.author, "kind": e.kind, "text": e.text}),
        )
        .collect();
    Ok(json!({
        "run": run.id,
        "objective": run.objective,
        "phase": run.phase.as_str(),
        "status": run.status.as_str(),
        "note": run.status_note,
        "repo": project.repo,
        "branch": run.branch(),
        "base": run.base_sha,
        "head": run.head_sha,
        "checks": run.config.checks,
        "agents": agents,
        "tasks": tasks,
        "log": log,
    }))
}

pub fn status_text(project: &Project, store: &Store, run: &Run) -> Result<String> {
    let mut out = format!(
        "Run {}  {} / {}{}\n{}\n\n",
        run.id,
        run.status.as_str(),
        run.phase.as_str(),
        if run.status_note.is_empty() {
            String::new()
        } else {
            format!("  ({})", run.status_note)
        },
        run.objective
    );
    let usage = usage(project, store, run)?;
    for slot in Slot::BOTH {
        let agent = store.agent(&run.id, slot)?;
        let state = session(project, &agent.instance).state;
        out.push_str(&format!(
            "{slot}  {state:<10} {:<40} {:>7} tokens out\n",
            engine::duty(store, run, slot)?.description(),
            usage[slot as usize].output
        ));
    }
    let board = prompts::board(store, run)?;
    if !board.is_empty() {
        out.push('\n');
        out.push_str(&board);
    }
    out.push('\n');
    let log = store.log_since(&run.id, 0)?;
    for entry in log.iter().skip(log.len().saturating_sub(8)) {
        out.push_str(&log_line(entry));
        out.push('\n');
    }
    Ok(out)
}

/// Print what is ready and what is missing. Returns whether all is well.
pub fn doctor(project: Option<&Project>) -> bool {
    let mut ok = true;
    let mut line = |good: bool, what: &str, detail: String| {
        ok &= good;
        println!("{} {what}: {detail}", if good { "ok  " } else { "FAIL" });
    };
    match git::run(std::path::Path::new("."), &["--version"]) {
        Ok(version) => line(true, "git", version),
        Err(e) => line(false, "git", format!("{e:#}")),
    }
    match accounts::claude_binary() {
        Ok(path) => {
            line(true, "claude", path);
            for slot in Slot::BOTH {
                let dir = accounts::config_dir(slot)
                    .ok()
                    .flatten()
                    .map_or("default sign-in".into(), |d| d.display().to_string());
                match accounts::identity(slot) {
                    Ok(id) if id.signed_in => line(
                        true,
                        &format!("account {slot}"),
                        format!("{} ({dir})", id.label),
                    ),
                    Ok(_) => line(
                        false,
                        &format!("account {slot}"),
                        format!("not signed in; run: claude-duo login {}", slot.key()),
                    ),
                    Err(e) => line(false, &format!("account {slot}"), format!("{e:#}")),
                }
            }
            match accounts::check_pair(false) {
                Ok(_) => line(true, "accounts", "two separate sign-ins".into()),
                Err(e) => line(false, "accounts", format!("{e:#}")),
            }
        }
        Err(e) => line(false, "claude", format!("{e:#}")),
    }
    for var in accounts::SHARED_AUTH_VARS {
        if std::env::var_os(var).is_some() {
            println!(
                "note {var} is set; Claude Duo ignores it so that each agent uses its own account"
            );
        }
    }
    match project {
        Some(project) => {
            line(true, "repository", project.repo.display().to_string());
            let identity = git::run(&project.repo, &["config", "user.email"]);
            line(
                identity.is_ok(),
                "git identity",
                identity.unwrap_or_else(|_| {
                    "missing; run: git config --global user.email / user.name".into()
                }),
            );
            if git::run(&project.repo, &["config", "--type=bool", "commit.gpgsign"])
                .is_ok_and(|v| v == "true")
            {
                println!(
                    "note commit.gpgsign is on: the agents' commits stall if your key asks for a passphrase"
                );
            }
            let mut config = RunConfig::default();
            super::session::default_checks(project, &mut config);
            println!(
                "note checks found: {}",
                if config.checks.is_empty() {
                    "none; the agents will have to agree on them, or pass --check".into()
                } else {
                    config.checks.join(" ; ")
                }
            );
            let wsl = std::fs::read_to_string("/proc/version")
                .is_ok_and(|v| v.to_ascii_lowercase().contains("microsoft"));
            if wsl && project.repo.starts_with("/mnt") {
                println!(
                    "note the repository is on a Windows drive; git is much faster under your WSL home"
                );
            }
        }
        None => println!("note not inside a git repository"),
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_text_describes_duties_without_changing_json_keys() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = Project {
            repo: dir.path().join("repo"),
            dir: dir.path().join("state"),
        };
        let store = project.store()?;
        let run = Run {
            id: "r".into(),
            objective: "test objective".into(),
            phase: Phase::Analysis,
            status: RunStatus::Active,
            status_note: String::new(),
            base_branch: "main".into(),
            base_sha: "base".into(),
            head_sha: "base".into(),
            config: RunConfig::default(),
            verify_rounds: 0,
            created_at: now(),
        };
        store.create_run(&run)?;
        store.set_analysis(&run.id, Slot::B, "analysis")?;

        let machine = status_json(&project, &store, &run)?;
        assert_eq!(machine["agents"][0]["duty"], "Analyze");
        assert_eq!(
            machine["agents"][1]["duty"],
            "Wait(\"A is still writing its independent analysis\")"
        );
        let human = status_text(&project, &store, &run)?;
        assert!(human.contains("analyzing"), "{human}");
        assert!(
            human.contains("waiting: A is still writing its independent analysis"),
            "{human}"
        );
        Ok(())
    }
}
