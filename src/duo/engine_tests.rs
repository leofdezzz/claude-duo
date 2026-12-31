use super::*;
use rand::{RngExt, SeedableRng, rngs::StdRng};

const LONG: &str =
    "Approach, risks and split, written long enough to count as a real analysis of the objective.";

fn store_with(id: &str, config: RunConfig) -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("duo.db")).unwrap();
    store
        .create_run(&Run {
            id: id.into(),
            objective: "objective".into(),
            phase: Phase::Analysis,
            status: RunStatus::Active,
            status_note: String::new(),
            base_branch: "main".into(),
            base_sha: "base".into(),
            head_sha: "base".into(),
            config,
            verify_rounds: 0,
            created_at: now(),
        })
        .unwrap();
    (dir, store)
}

fn spec(id: &str, files: &[&str], deps: &[&str], difficulty: i64) -> TaskSpec {
    TaskSpec {
        id: id.into(),
        title: format!("task {id}"),
        description: String::new(),
        acceptance: String::new(),
        difficulty,
        deps: deps.iter().map(|s| s.to_string()).collect(),
        files: files.iter().map(|s| s.to_string()).collect(),
        prefer: String::new(),
    }
}

fn plan(tasks: Vec<TaskSpec>) -> Plan {
    Plan {
        summary: "plan".into(),
        objections: vec!["the previous split overlaps".into()],
        decisions: vec!["use one module per task".into()],
        setup: vec![],
        checks: vec!["true".into()],
        no_checks_reason: String::new(),
        tasks,
    }
}

fn duty_of(store: &Store, slot: Slot) -> Duty {
    duty(store, &store.run("r").unwrap(), slot).unwrap()
}

/// Run analysis and debate so `tasks` are on the board.
fn at_work(tasks: Vec<TaskSpec>) -> (tempfile::TempDir, Store) {
    let (dir, store) = store_with("r", RunConfig::default());
    for slot in Slot::BOTH {
        submit_analysis(&store, "r", slot, LONG).unwrap();
    }
    let first = first_drafter(&store.run("r").unwrap());
    propose(&store, "r", first, plan(tasks)).unwrap();
    accept_plan(&store, "r", first.other(), "checked files and order", false).unwrap();
    (dir, store)
}

fn submit(store: &Store, slot: Slot, task: &str) {
    submitted(store, "r", slot, task, "sha", "tree", "done").unwrap();
}

#[test]
fn patterns_normalize_and_reject_escapes() {
    assert_eq!(normalize_pattern("./src\\auth/").unwrap(), "src/auth/**");
    for bad in ["", "/etc/passwd", "../x", "a/../../x", "C:\\x", "~/x"] {
        assert!(normalize_pattern(bad).is_err(), "{bad}");
    }
}

#[test]
fn overlap_is_conservative_but_not_blind() {
    for (a, b, expected) in [
        ("src/a.rs", "src/a.rs", true),
        ("src/a.rs", "src/b.rs", false),
        ("src/**", "src/a/b.rs", true),
        ("src", "src/a.rs", true),
        ("src", "srcs/a.rs", false),
        ("src/*.rs", "src/*.ts", false),
        ("src/**", "docs/**", false),
        ("src/**", "src/auth/**", true),
        ("**/*.md", "docs/guide.md", true),
    ] {
        assert_eq!(patterns_overlap(a, b), expected, "{a} vs {b}");
        assert_eq!(patterns_overlap(b, a), expected, "{b} vs {a}");
    }
}

#[test]
fn analyses_are_blind_and_open_the_debate_together() {
    let (_dir, store) = store_with("r", RunConfig::default());
    assert!(submit_analysis(&store, "r", Slot::A, "short").is_err());
    submit_analysis(&store, "r", Slot::A, LONG).unwrap();
    assert!(!duty_of(&store, Slot::A).is_actionable());
    assert_eq!(duty_of(&store, Slot::B), Duty::Analyze);
    assert_eq!(store.run("r").unwrap().phase, Phase::Analysis);
    submit_analysis(&store, "r", Slot::B, LONG).unwrap();
    assert_eq!(store.run("r").unwrap().phase, Phase::Debate);
}

#[test]
fn nobody_implements_or_approves_alone() {
    let (_dir, store) = store_with("r", RunConfig::default());
    for slot in Slot::BOTH {
        submit_analysis(&store, "r", slot, LONG).unwrap();
    }
    let first = first_drafter(&store.run("r").unwrap());
    let draft = || plan(vec![spec("T1", &["a"], &[], 1)]);
    assert!(propose(&store, "r", first.other(), draft()).is_err());
    propose(&store, "r", first, draft()).unwrap();
    assert!(accept_plan(&store, "r", first, "my own plan is great", false).is_err());
    assert!(accept_plan(&store, "r", first.other(), "ok", false).is_err());
    assert!(claim(&store, "r", first, "T1").is_err());
    // An objection without an alternative is refused before the last round.
    assert!(accept_plan(&store, "r", first.other(), "I do not like this split", true).is_err());
}

#[test]
fn debate_ends_at_the_limit_with_the_dissent_on_record() {
    let (_dir, store) = store_with("r", RunConfig::default());
    for slot in Slot::BOTH {
        submit_analysis(&store, "r", slot, LONG).unwrap();
    }
    let mut author = first_drafter(&store.run("r").unwrap());
    for _ in 0..4 {
        propose(&store, "r", author, plan(vec![spec("T1", &["a"], &[], 1)])).unwrap();
        author = author.other();
    }
    let draft = plan(vec![spec("T1", &["a"], &[], 1)]);
    assert!(propose(&store, "r", author, draft).is_err());
    accept_plan(&store, "r", author, "still too coupled for me", true).unwrap();
    assert_eq!(store.run("r").unwrap().phase, Phase::Work);
    assert!(
        store
            .notes("r")
            .unwrap()
            .iter()
            .any(|(_, t)| t.starts_with("Dissent"))
    );
}

#[test]
fn plans_are_validated() {
    let check = |tasks: Vec<TaskSpec>| check_specs(&mut { tasks }, &[], 40);
    assert!(check(vec![]).is_err());
    assert!(check(vec![spec("main", &["a"], &[], 1)]).is_err());
    assert!(check(vec![spec("T1", &[], &[], 1)]).is_err());
    assert!(check(vec![spec("T1", &["a"], &[], 9)]).is_err());
    assert!(check(vec![spec("T1", &["a"], &["T9"], 1)]).is_err());
    assert!(check(vec![spec("T1", &["a"], &[], 1), spec("t1", &["b"], &[], 1)]).is_err());
    let cycle = vec![
        spec("T1", &["a"], &["T2"], 1),
        spec("T2", &["b"], &["T1"], 1),
    ];
    assert!(check(cycle).is_err());
}

#[test]
fn scheduling_follows_dependencies_files_and_load() {
    let (_dir, store) = at_work(vec![
        spec("T1", &["core/"], &[], 3),
        spec("T2", &["core/x.rs"], &[], 5),
        spec("T3", &["docs/"], &[], 1),
        spec("T4", &["app/"], &["T1"], 5),
    ]);
    // T1 unblocks T4, so it is worth more than the harder but isolated T2.
    assert_eq!(duty_of(&store, Slot::A), Duty::Claim("T1".into()));
    claim(&store, "r", Slot::A, "T1").unwrap();
    // T2 overlaps T1's files and T4 waits for it.
    assert_eq!(duty_of(&store, Slot::B), Duty::Claim("T3".into()));
    claim(&store, "r", Slot::B, "T3").unwrap();
    submit(&store, Slot::A, "T1");
    // Reviewing comes before B's own work: it unblocks A.
    assert_eq!(duty_of(&store, Slot::B), Duty::Review("T1".into()));
    assert!(
        reviewable(&store, "r", Slot::A, "T1").is_err(),
        "no self review"
    );
    merged(&store, "r", Slot::B, "T1", "head1", "looks right").unwrap();
    assert_eq!(store.run("r").unwrap().head_sha, "head1");
    assert_eq!(duty_of(&store, Slot::A), Duty::Claim("T2".into()));
}

#[test]
fn reservations_stop_the_peer_and_defer_resolves_it() {
    let (_dir, store) = at_work(vec![
        spec("T1", &["a/"], &[], 3),
        spec("T2", &["b/"], &[], 1),
    ]);
    claim(&store, "r", Slot::A, "T1").unwrap();
    claim(&store, "r", Slot::B, "T2").unwrap();
    let error = reserve(&store, "r", Slot::B, "a/x.rs")
        .unwrap_err()
        .to_string();
    assert!(error.contains("reserved by A for T1") && error.contains("defer T2 --until T1"));
    assert_eq!(reserve(&store, "r", Slot::B, "c.rs").unwrap(), "T2");
    defer(&store, "r", Slot::B, "T2", "T1").unwrap();
    assert!(!duty_of(&store, Slot::B).is_actionable());
    assert!(defer(&store, "r", Slot::A, "T1", "T2").is_err());
    submit(&store, Slot::A, "T1");
    merged(&store, "r", Slot::B, "T1", "h", "fine").unwrap();
    assert_eq!(duty_of(&store, Slot::B), Duty::Claim("T2".into()));
}

#[test]
fn review_rounds_swap_the_owner_then_block() {
    let (_dir, store) = at_work(vec![
        spec("T1", &["a"], &[], 1),
        spec("T2", &["b"], &["T1"], 1),
    ]);
    claim(&store, "r", Slot::A, "T1").unwrap();
    for _ in 0..3 {
        submit(&store, Slot::A, "T1");
        send_back(&store, "r", Slot::B, "T1", "the edge case still fails").unwrap();
    }
    assert_eq!(store.task("r", "T1").unwrap().owner, Some(Slot::B));
    for _ in 0..3 {
        submit(&store, Slot::B, "T1");
        send_back(&store, "r", Slot::A, "T1", "the edge case still fails").unwrap();
    }
    // Blocked spreads to T2, and the run moves on instead of hanging.
    for id in ["T1", "T2"] {
        assert_eq!(store.task("r", id).unwrap().status, TaskStatus::Blocked);
    }
    assert_eq!(store.run("r").unwrap().phase, Phase::Verify);
}

#[test]
fn refused_tasks_go_to_the_peer_once() {
    let (_dir, store) = at_work(vec![spec("T1", &["a"], &[], 1)]);
    claim(&store, "r", Slot::A, "T1").unwrap();
    give_up(&store, "r", Slot::A, "T1", "needs a tool I lack").unwrap();
    assert!(!duty_of(&store, Slot::A).is_actionable());
    claim(&store, "r", Slot::B, "T1").unwrap();
    give_up(&store, "r", Slot::B, "T1", "I cannot do it either").unwrap();
    assert_eq!(store.task("r", "T1").unwrap().status, TaskStatus::Blocked);
}

#[test]
fn finishing_needs_both_signatures_on_the_same_commit() {
    let (_dir, store) = at_work(vec![spec("T1", &["a"], &[], 1)]);
    claim(&store, "r", Slot::A, "T1").unwrap();
    submit(&store, Slot::A, "T1");
    merged(&store, "r", Slot::B, "T1", "h1", "fine").unwrap();
    assert!(!finish(&store, "r", Slot::A, "ran the suite and the demo").unwrap());
    add_tasks(&store, "r", Slot::B, vec![spec("", &["b"], &[], 1)]).unwrap();
    assert_eq!(store.run("r").unwrap().phase, Phase::Work);
    let Duty::Claim(id) = duty_of(&store, Slot::B) else {
        panic!("new task should be claimable");
    };
    claim(&store, "r", Slot::B, &id).unwrap();
    submit(&store, Slot::B, &id);
    merged(&store, "r", Slot::A, &id, "h2", "fine").unwrap();
    // A's earlier signature was for h1, so it has to verify again.
    assert_eq!(duty_of(&store, Slot::A), Duty::Verify);
    assert!(!finish(&store, "r", Slot::A, "ran the suite and the demo").unwrap());
    assert!(finish(&store, "r", Slot::B, "compared with the objective").unwrap());
    assert_eq!(duty_of(&store, Slot::A), Duty::Done);
}

#[test]
fn chat_is_capped_until_the_board_moves() {
    let (_dir, store) = at_work(vec![spec("T1", &["a"], &[], 1)]);
    spend_chat(&store, "r", Slot::A, "same").unwrap();
    assert!(spend_chat(&store, "r", Slot::A, "same").is_err());
    for i in 1..6 {
        spend_chat(&store, "r", Slot::A, &format!("m{i}")).unwrap();
    }
    assert!(spend_chat(&store, "r", Slot::A, "one more").is_err());
    spend_chat(&store, "r", Slot::B, "B has its own budget").unwrap();
    claim(&store, "r", Slot::B, "T1").unwrap();
    spend_chat(&store, "r", Slot::A, "one more").unwrap();
}

#[test]
fn state_survives_reopening() {
    let (dir, store) = at_work(vec![spec("T1", &["a"], &[], 1)]);
    claim(&store, "r", Slot::A, "T1").unwrap();
    drop(store);
    let store = Store::open(&dir.path().join("duo.db")).unwrap();
    assert_eq!(duty_of(&store, Slot::A), Duty::Continue("T1".into()));
    assert_eq!(release_agent(&store, "r", Slot::A).unwrap(), ["T1"]);
    assert_eq!(duty_of(&store, Slot::B), Duty::Claim("T1".into()));
}

/// Two erratic peers that reject, dispute, refuse, defer, drop, add and die at
/// random must always reach the end, and never both wait.
#[test]
fn random_peers_never_deadlock_and_always_finish() {
    for seed in 0..150u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let (_dir, store) = store_with("r", RunConfig::default());
        store
            .conn
            .execute_batch("PRAGMA synchronous = OFF")
            .unwrap();
        let mut heads = 0;
        let mut steps = 0;
        loop {
            let run = store.run("r").unwrap();
            if run.status == RunStatus::Done {
                break;
            }
            steps += 1;
            assert!(steps < 3000, "seed {seed}: no end in sight");
            let ready: Vec<Slot> = Slot::BOTH
                .into_iter()
                .filter(|s| duty(&store, &run, *s).unwrap().is_actionable())
                .collect();
            assert!(
                !ready.is_empty(),
                "seed {seed}: both peers wait in {:?}",
                run.phase
            );
            let slot = ready[rng.random_range(0..ready.len())];
            let luck = rng.random_range(0..100);
            match duty(&store, &run, slot).unwrap() {
                Duty::Analyze => submit_analysis(&store, "r", slot, LONG).unwrap(),
                Duty::Draft { .. } => {
                    propose(&store, "r", slot, random_plan(&mut rng)).unwrap();
                }
                Duty::Vote { last: false, .. } if luck < 60 => {
                    propose(&store, "r", slot, random_plan(&mut rng)).unwrap();
                }
                Duty::Vote { last, .. } => accept_plan(
                    &store,
                    "r",
                    slot,
                    "weighed the trade-offs",
                    last && luck < 50,
                )
                .unwrap(),
                Duty::Review(id) if luck < 55 => {
                    send_back(&store, "r", slot, &id, "not good enough yet").unwrap();
                }
                Duty::Review(id) => {
                    heads += 1;
                    merged(&store, "r", slot, &id, &format!("h{heads}"), "good").unwrap();
                }
                Duty::Continue(id) | Duty::Fix(id) => match luck {
                    0..10 => give_up(&store, "r", slot, &id, "cannot do this one").unwrap(),
                    10..15 => drop(release_agent(&store, "r", slot).unwrap()),
                    15..30 => {
                        let other = store
                            .tasks("r")
                            .unwrap()
                            .into_iter()
                            .find(|t| t.owner == Some(slot.other()) && t.status.is_active());
                        if let Some(other) = other {
                            let _ = defer(&store, "r", slot, &id, &other.id);
                        }
                    }
                    _ => submit(&store, slot, &id),
                },
                Duty::Claim(id) => match luck {
                    0..5 => {
                        let _ = drop_task(&store, "r", slot, &id, "nobody needs this one");
                    }
                    5..10 => {
                        let _ = add_tasks(&store, "r", slot, vec![spec("", &["z/"], &[&id], 2)]);
                    }
                    _ => drop(claim(&store, "r", slot, &id).unwrap()),
                },
                Duty::Verify if luck < 40 => {
                    if add_tasks(&store, "r", slot, vec![spec("", &["y/"], &[], 2)]).is_err() {
                        finish(&store, "r", slot, "limit reached, signing off").unwrap();
                    }
                }
                Duty::Verify => {
                    let _ = finish(&store, "r", slot, "checked everything again").unwrap();
                }
                other => panic!("not actionable: {other:?}"),
            }
        }
    }
}

fn random_plan(rng: &mut StdRng) -> Plan {
    let folders = ["a/", "b/", "a/x.rs", "c/*.rs", "**/*.md", "d/"];
    let count = rng.random_range(1..8);
    let tasks = (0..count)
        .map(|i| {
            let mut task = spec(
                &format!("T{i}"),
                &[folders[rng.random_range(0..folders.len())]],
                &[],
                rng.random_range(1..6),
            );
            if i > 0 && rng.random_range(0..2) == 0 {
                task.deps.push(format!("T{}", rng.random_range(0..i)));
            }
            task.prefer = ["", "a", "b", "any"][rng.random_range(0..4)].into();
            task
        })
        .collect();
    plan(tasks)
}

#[test]
fn duty_descriptions_are_human_readable_and_keep_stable_keys() {
    use Duty::*;
    let cases = [
        (Analyze, "analyzing", "Analyze"),
        (
            Draft { version: 1 },
            "drafting plan v1",
            "Draft { version: 1 }",
        ),
        (
            Vote {
                version: 2,
                last: false,
            },
            "reviewing plan v2",
            "Vote { version: 2, last: false }",
        ),
        (
            Vote {
                version: 4,
                last: true,
            },
            "reviewing plan v4 (final round)",
            "Vote { version: 4, last: true }",
        ),
        (Review("T1".into()), "reviewing T1", r#"Review("T1")"#),
        (Continue("T2".into()), "working on T2", r#"Continue("T2")"#),
        (Fix("T3".into()), "fixing T3", r#"Fix("T3")"#),
        (Claim("T4".into()), "claiming T4", r#"Claim("T4")"#),
        (Verify, "verifying the result", "Verify"),
        (
            Wait("peer holds T1".into()),
            "waiting: peer holds T1",
            r#"Wait("peer holds T1")"#,
        ),
        (Wait("".into()), "waiting", r#"Wait("")"#),
        (
            Paused("by user".into()),
            "paused: by user",
            r#"Paused("by user")"#,
        ),
        (Paused("".into()), "paused", r#"Paused("")"#),
        (Done, "done", "Done"),
    ];
    for (duty, description, key) in cases {
        assert_eq!(duty.description(), description, "{duty:?}");
        assert_eq!(duty.key(), key, "{duty:?}");
    }
}
