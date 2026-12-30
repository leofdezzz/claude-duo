//! The moves against real git repositories and worktrees.

use std::path::Path;

use super::*;
use crate::duo::engine::{Plan, accept_plan, propose, submit_analysis};

struct Duo {
    root: tempfile::TempDir,
    a: Ctx,
    b: Ctx,
}

fn task(id: &str, files: &[&str], deps: &[&str], prefer: &str) -> TaskSpec {
    serde_json::from_value(serde_json::json!({
        "id": id, "title": format!("task {id}"), "files": files, "deps": deps, "prefer": prefer,
    }))
    .unwrap()
}

impl Duo {
    /// A run whose plan is already agreed.
    fn new(check: &str, tasks: Vec<TaskSpec>) -> Duo {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo with space");
        std::fs::create_dir(&repo).unwrap();
        git::run(&repo, &["init", "-q", "-b", "trunk"]).unwrap();
        git::run(&repo, &["config", "user.name", "Test"]).unwrap();
        git::run(&repo, &["config", "user.email", "test@example.invalid"]).unwrap();
        git::run(&repo, &["config", "core.autocrlf", "false"]).unwrap();
        std::fs::write(repo.join("shared.txt"), "one\ntwo\nthree\n").unwrap();
        git::run(&repo, &["add", "."]).unwrap();
        git::run(&repo, &["commit", "-qm", "base"]).unwrap();
        let project = Project {
            repo: repo.clone(),
            dir: root.path().join("state"),
        };
        std::fs::create_dir_all(&project.dir).unwrap();
        let sha = git::head(&repo).unwrap();
        for slot in Slot::BOTH {
            git::ensure_worktree(&repo, &project.worktree(slot), &sha).unwrap();
        }
        let config = RunConfig {
            checks: if check.is_empty() {
                vec![]
            } else {
                vec![check.into()]
            },
            ..RunConfig::default()
        };
        let store = project.store().unwrap();
        store
            .create_run(&Run {
                id: "r1".into(),
                objective: "o".into(),
                phase: Phase::Analysis,
                status: RunStatus::Active,
                status_note: String::new(),
                base_branch: "trunk".into(),
                base_sha: sha.clone(),
                head_sha: sha,
                config,
                verify_rounds: 0,
                created_at: now(),
            })
            .unwrap();
        for slot in Slot::BOTH {
            submit_analysis(
                &store,
                "r1",
                slot,
                &"approach, risks and tasks. ".repeat(12),
            )
            .unwrap();
        }
        let first = crate::duo::engine::first_drafter(&store.run("r1").unwrap());
        let plan = Plan {
            summary: "plan".into(),
            no_checks_reason: "nothing to run in this test".into(),
            tasks,
            setup: vec![],
            decisions: vec![],
            checks: vec![],
            objections: vec![],
        };
        propose(&store, "r1", first, plan).unwrap();
        accept_plan(
            &store,
            "r1",
            first.other(),
            "checked against the code",
            false,
        )
        .unwrap();
        let ctx = |slot| Ctx {
            project: project.clone(),
            store: project.store().unwrap(),
            run_id: "r1".into(),
            slot,
        };
        Duo {
            a: ctx(Slot::A),
            b: ctx(Slot::B),
            root,
        }
    }

    fn head(&self) -> String {
        self.a.run().unwrap().head_sha
    }

    fn shown(&self, path: &str) -> String {
        git::run(
            &self.a.project.repo,
            &["show", &format!("duo/r1/main:{path}")],
        )
        .unwrap()
    }
}

fn edit(ctx: &Ctx, path: &str, text: &str) {
    let tree = ctx.project.worktree(ctx.slot);
    let file = tree.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
    git::run(&tree, &["add", "-A"]).unwrap();
    git::run(&tree, &["commit", "-qm", "work"]).unwrap();
}

fn error<T>(result: Result<T>) -> String {
    format!("{:#}", result.err().expect("should have been refused"))
}

const REVIEW: &str = "read the diff and ran it";

#[test]
fn a_task_travels_from_claim_to_merge() {
    let duo = Duo::new(
        "git grep -q made -- a.txt",
        vec![task("T1", &["a.txt"], &[], "a")],
    );
    let base = duo.head();
    let text = duo.a.next().unwrap();
    assert!(text.contains("WORK ON T1"), "{text}");
    assert!(duo.b.next().unwrap().contains("WAIT"));

    let refused = error(duo.a.submit("T1", "nothing yet", false));
    assert!(refused.contains("no changes"), "{refused}");
    edit(&duo.a, "a.txt", "wrong");
    let refused = error(duo.a.submit("T1", "did it", false));
    assert!(refused.contains("checks failed"), "{refused}");
    assert_eq!(
        duo.a.store.task("r1", "T1").unwrap().status,
        TaskStatus::Doing
    );

    edit(&duo.a, "a.txt", "made");
    std::fs::write(duo.a.project.worktree(Slot::A).join("loose.txt"), "x").unwrap();
    assert!(error(duo.a.submit("T1", "did it", false)).contains("uncommitted"));
    std::fs::remove_file(duo.a.project.worktree(Slot::A).join("loose.txt")).unwrap();
    duo.a.submit("T1", "did it", false).unwrap();

    // Nobody approves their own work, nor work they have not looked at.
    assert!(duo.a.approve_task("T1", REVIEW).is_err());
    assert!(error(duo.b.approve_task("T1", REVIEW)).contains("not looked"));
    assert_eq!(duo.head(), base);
    assert!(duo.b.next().unwrap().contains("REVIEW"));
    let review = duo.b.project.review_tree(Slot::B).join("a.txt");
    assert_eq!(std::fs::read_to_string(review).unwrap(), "made");

    duo.b
        .request_changes("T1", "a.txt lacks its second line")
        .unwrap();
    let text = duo.a.next().unwrap();
    assert!(
        text.contains("FIX T1") && text.contains("second line"),
        "{text}"
    );
    assert!(error(duo.a.submit("T1", "same", false)).contains("nothing changed"));
    edit(&duo.a, "a.txt", "made\ntwice\n");
    duo.a.submit("T1", "added it", false).unwrap();
    // The earlier look does not cover the new version.
    assert!(error(duo.b.approve_task("T1", REVIEW)).contains("not looked"));
    duo.b.next().unwrap();
    duo.b.approve_task("T1", REVIEW).unwrap();
    assert_eq!(duo.shown("a.txt"), "made\ntwice");
    assert_eq!(
        git::run(&duo.a.project.repo, &["rev-parse", "duo/r1/main"]).unwrap(),
        duo.head()
    );
    // The user's own checkout is untouched.
    assert_eq!(git::head(&duo.a.project.repo).unwrap(), base);
    assert!(!duo.a.project.repo.join("a.txt").exists());

    for ctx in [&duo.a, &duo.b] {
        assert!(ctx.next().unwrap().contains("FINAL CHECK"));
        assert!(ctx.project.worktree(ctx.slot).join("a.txt").exists());
        engine::finish(
            &ctx.store,
            "r1",
            ctx.slot,
            "ran it and it does what was asked",
        )
        .unwrap();
    }
    assert_eq!(duo.a.run().unwrap().status, RunStatus::Done);
}

#[test]
fn files_reserved_by_the_peer_are_refused_even_through_the_shell() {
    let duo = Duo::new(
        "",
        vec![task("T1", &["a/"], &[], "a"), task("T2", &["b/"], &[], "b")],
    );
    duo.a.next().unwrap();
    duo.b.next().unwrap();
    edit(&duo.b, "b/ok.txt", "x");
    edit(&duo.b, "a/intruder.txt", "x");
    let refused = error(duo.b.submit("T2", "did it", false));
    assert!(refused.contains("a/intruder.txt"), "{refused}");
}

#[test]
fn work_that_no_longer_merges_goes_back_to_its_author() {
    let duo = Duo::new(
        "",
        vec![
            task("T1", &["shared.txt"], &[], "a"),
            task("T2", &["other.txt"], &[], "b"),
        ],
    );
    duo.a.next().unwrap();
    duo.b.next().unwrap();
    edit(&duo.b, "other.txt", "b");
    duo.b.submit("T2", "did it", false).unwrap();
    edit(&duo.a, "shared.txt", "ONE\ntwo\nthree\n");
    duo.a.submit("T1", "did it", false).unwrap();
    // Someone lands a clashing change on the recorded head meanwhile.
    let repo = &duo.a.project.repo;
    std::fs::write(repo.join("shared.txt"), "uno\ntwo\nthree\n").unwrap();
    git::run(repo, &["commit", "-qam", "clash"]).unwrap();
    duo.a
        .store
        .set_head("r1", &git::head(repo).unwrap())
        .unwrap();

    duo.b.next().unwrap();
    duo.b.approve_task("T1", REVIEW).unwrap();
    let back = duo.a.store.task("r1", "T1").unwrap();
    assert_eq!(back.status, TaskStatus::Changes);
    assert!(back.feedback.contains("shared.txt"), "{}", back.feedback);
    assert_eq!(duo.shown("shared.txt"), "uno\ntwo\nthree");

    // T2 is clean, so A can still merge it on top.
    let mut text = duo.a.next().unwrap();
    if text.contains("REVIEW") {
        duo.a.approve_task("T2", REVIEW).unwrap();
        text = duo.a.next().unwrap();
    }
    assert!(text.contains("FIX T1"), "{text}");
    assert!(error(duo.a.submit("T1", "again", true)).contains("conflicts"));
    let tree = duo.a.project.worktree(Slot::A);
    assert!(git::run(&tree, &["merge", "duo/r1/main"]).is_err());
    std::fs::write(tree.join("shared.txt"), "UNO\ntwo\nthree\n").unwrap();
    git::run(&tree, &["commit", "-qam", "resolve"]).unwrap();
    duo.a.submit("T1", "resolved", false).unwrap();
    duo.b.next().unwrap();
    duo.b.approve_task("T1", REVIEW).unwrap();
    assert_eq!(duo.shown("shared.txt"), "UNO\ntwo\nthree");
}

/// Each passes alone and both merge cleanly, but not together.
#[test]
fn checks_run_again_on_the_merged_result() {
    let duo = Duo::new(
        "git grep -q x -- a.txt b.txt; test $(git ls-files a.txt b.txt | wc -l) -lt 2",
        vec![
            task("T1", &["a.txt"], &[], "a"),
            task("T2", &["b.txt"], &[], "b"),
        ],
    );
    if cfg!(windows) {
        return;
    }
    duo.a.next().unwrap();
    duo.b.next().unwrap();
    edit(&duo.a, "a.txt", "x");
    edit(&duo.b, "b.txt", "x");
    duo.a.submit("T1", "did it", false).unwrap();
    duo.b.submit("T2", "did it", false).unwrap();
    duo.b.next().unwrap();
    duo.b.approve_task("T1", REVIEW).unwrap();
    let head = duo.head();
    duo.a.next().unwrap();
    let text = duo.a.approve_task("T2", REVIEW).unwrap();
    assert!(text.contains("went back"), "{text}");
    assert_eq!(duo.head(), head);
    assert_eq!(
        git::run(&duo.a.project.repo, &["rev-parse", "duo/r1/main"]).unwrap(),
        head
    );
}

#[test]
fn an_abandoned_task_keeps_its_uncommitted_work() {
    let duo = Duo::new("", vec![task("T1", &["a.txt"], &[], "a")]);
    duo.a.next().unwrap();
    let tree = duo.a.project.worktree(Slot::A);
    std::fs::write(tree.join("a.txt"), "half done").unwrap();
    let freed = release_agent(&duo.a.project, &duo.a.run().unwrap(), Slot::A).unwrap();
    assert_eq!(freed, ["T1"]);
    let text = duo.b.next().unwrap();
    assert!(text.contains("WORK ON T1"), "{text}");
    let taken: &Path = &duo.b.project.worktree(Slot::B).join("a.txt");
    assert_eq!(std::fs::read_to_string(taken).unwrap(), "half done");
    assert!(duo.root.path().exists());
}

#[test]
fn report_keeps_multiline_text_in_its_list_item() -> Result<()> {
    let duo = Duo::new("cargo test", vec![task("T1", &["a.txt"], &[], "a")]);
    let store = &duo.a.store;
    let run = duo.a.run()?;
    let first = crate::duo::engine::first_drafter(&run);
    let report = || crate::duo::prompts::report(store, &run);

    let mut task = store.task("r1", "T1")?;
    task.status = TaskStatus::Blocked;
    task.note = "waiting".into();
    store.save_task("r1", &task)?;
    store.add_note("r1", "A", "keep the API")?;
    store.set_finish("r1", Slot::B, Some(&run.head_sha), "verified")?;
    let single = report()?;
    assert_eq!(
        single.split_once("## Plans\n").unwrap().1,
        format!(
            "- v1 by {first}: approved. checked against the code\n\n\
             ## Tasks\n- T1 task T1: blocked. Done by -, reviewed by -. waiting\n\n\
             ## Decisions and notes\n- [A] keep the API\n\n\
             ## Sign-off\n- A: not signed\n- B: verified\n\n\
             Checks on every merge: cargo test\n"
        )
    );

    store.set_verdict("r1", 1, "approved", "checked\n# evidence")?;
    task.note = "waiting\nfor input".into();
    store.save_task("r1", &task)?;
    store.add_note("r1", "B", "decision\n## reason\nmore detail")?;
    store.set_finish("r1", Slot::A, Some(&run.head_sha), "tested\r\nall green")?;
    let multi = report()?;
    assert!(multi.contains(&format!(
        "- v1 by {first}: approved. checked\n  \\# evidence\n"
    )));
    assert!(
        multi.contains("- T1 task T1: blocked. Done by -, reviewed by -. waiting\n  for input\n")
    );
    assert!(multi.contains("- [B] decision\n  \\## reason\n  more detail\n"));
    assert!(multi.contains("- A: tested\n  all green\n- B: verified\n"));

    task.status = TaskStatus::Merged;
    task.summary = "fixed\r# tests".into();
    store.save_task("r1", &task)?;
    assert!(report()?.contains("reviewed by -. fixed\n  \\# tests\n"));
    Ok(())
}
