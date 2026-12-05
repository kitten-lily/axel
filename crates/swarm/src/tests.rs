use std::path::Path;

use crate::*;

fn spec() -> RunSpec {
    RunSpec {
        run_id: "run-1".into(),
        root_thread: "thread-1".into(),
        controller_environment: "local".into(),
        limits: Limits {
            active_max: 2,
            starts_max: 6,
            tasks_max: 8,
            depth_max: 2,
            commands_max: 100,
            spend_microusd_max: 1_000,
            lease_ms: 100,
            deadline_ms: 1_000,
        },
    }
}

fn open(path: &Path, spec: &RunSpec) -> RunStore {
    let mut store = RunStore::open(path).unwrap();
    store.create(spec).unwrap();
    store
}

fn request(id: u32, at_ms: u64, command: Command) -> Request {
    Request {
        request_id: format!("request-{id}"),
        at_ms,
        command,
    }
}

fn execute(store: &mut RunStore, id: u32, at_ms: u64, command: Command) -> Execution {
    store
        .execute("run-1", &request(id, at_ms, command))
        .unwrap()
}

fn post(store: &mut RunStore, id: u32) -> TaskId {
    let receipt = execute(
        store,
        id,
        1,
        Command::Post {
            brief: "Find evidence".into(),
            dependencies: vec![],
        },
    )
    .receipt;
    let Receipt::Task(task) = receipt else {
        panic!("post returns a task")
    };
    task
}

fn admit(store: &mut RunStore, id: u32, task: TaskId, at_ms: u64) -> AttemptId {
    let receipt = execute(
        store,
        id,
        at_ms,
        Command::Admit {
            task,
            parent: None,
            reservation_microusd: 100,
        },
    )
    .receipt;
    let Receipt::Attempt(attempt) = receipt else {
        panic!("admit returns an attempt")
    };
    attempt
}

fn running(store: &mut RunStore) -> AttemptId {
    let task = post(store, 1);
    let attempt = admit(store, 2, task, 1);
    execute(store, 3, 1, Command::BeginLaunch { attempt });
    execute(
        store,
        4,
        1,
        Command::Observe {
            attempt,
            observation: Observation::Live {
                session_id: "native-1".into(),
            },
        },
    );
    attempt
}

#[test]
fn admission_is_durable_and_request_keys_cannot_change_meaning() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.db");
    let mut store = open(&path, &spec());
    let task = post(&mut store, 1);
    let attempt = admit(&mut store, 2, task, 1);
    let before = store.state("run-1").unwrap();
    drop(store);
    let mut store = RunStore::open(&path).unwrap();
    let duplicate = store
        .execute(
            "run-1",
            &request(
                2,
                1,
                Command::Admit {
                    task,
                    parent: None,
                    reservation_microusd: 100,
                },
            ),
        )
        .unwrap();
    assert!(duplicate.is_duplicate);
    assert_eq!(duplicate.receipt, Receipt::Attempt(attempt));
    assert!(
        store
            .execute("run-1", &request(2, 1, Command::Pause))
            .is_err()
    );
    assert_eq!(store.state("run-1").unwrap(), before);
}

#[test]
fn fake_host_never_spawns_again_after_a_lost_launch_reply() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.db");
    let mut store = open(&path, &spec());
    let task = post(&mut store, 1);
    let attempt = admit(&mut store, 2, task, 1);
    // The fake host may start only after the fresh launch intent commits.
    let launch = request(3, 1, Command::BeginLaunch { attempt });
    let first = store.execute("run-1", &launch).unwrap();
    let mut launches = u32::from(!first.is_duplicate);
    drop(store);
    let mut store = RunStore::open(&path).unwrap();
    assert_eq!(
        store.state("run-1").unwrap().attempts[&attempt].phase,
        AttemptPhase::Launching
    );
    let repeated = store.execute("run-1", &launch).unwrap();
    launches += u32::from(!repeated.is_duplicate);
    assert_eq!(launches, 1);
    assert!(
        store
            .execute("run-1", &request(5, 1, Command::BeginLaunch { attempt }))
            .is_err()
    );
    execute(
        &mut store,
        6,
        1,
        Command::Observe {
            attempt,
            observation: Observation::Unknown,
        },
    );
    assert_eq!(store.state("run-1").unwrap().active(), 1);
    execute(
        &mut store,
        7,
        1,
        Command::Observe {
            attempt,
            observation: Observation::Live {
                session_id: "reconciled".into(),
            },
        },
    );
    assert_eq!(store.state("run-1").unwrap().active(), 1);
}

#[test]
fn expiry_fences_results_without_releasing_capacity_or_money() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir.path().join("run.db"), &spec());
    let old = running(&mut store);
    let replacement = admit(&mut store, 5, TaskId(1), 101);
    assert_ne!(old, replacement);
    for command in [
        Command::Renew { attempt: old },
        Command::Submit {
            attempt: old,
            evidence: "stale result".into(),
        },
        Command::Accept { attempt: old },
    ] {
        assert!(store.execute("run-1", &request(6, 101, command)).is_err());
    }
    let state = store.state("run-1").unwrap();
    assert_eq!(state.active(), 2);
    assert_eq!(state.committed_microusd(), 200);
    execute(
        &mut store,
        7,
        101,
        Command::Observe {
            attempt: old,
            observation: Observation::Exited { usage_microusd: 40 },
        },
    );
    let state = store.state("run-1").unwrap();
    assert_eq!(state.active(), 1);
    assert_eq!(state.committed_microusd(), 140);
}

#[test]
fn evidence_exit_and_current_lease_are_required_for_acceptance() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir.path().join("run.db"), &spec());
    let attempt = running(&mut store);
    assert!(
        store
            .execute("run-1", &request(5, 1, Command::Accept { attempt }))
            .is_err()
    );
    execute(
        &mut store,
        6,
        1,
        Command::Submit {
            attempt,
            evidence: "report:sha256:abc".into(),
        },
    );
    assert!(
        store
            .execute("run-1", &request(7, 1, Command::Accept { attempt }))
            .is_err()
    );
    execute(
        &mut store,
        8,
        1,
        Command::Observe {
            attempt,
            observation: Observation::Exited { usage_microusd: 80 },
        },
    );
    execute(&mut store, 9, 1, Command::Accept { attempt });
    assert!(store.state("run-1").unwrap().tasks[&TaskId(1)].is_accepted);
    assert!(
        store
            .execute(
                "run-1",
                &request(
                    10,
                    1,
                    Command::Observe {
                        attempt,
                        observation: Observation::Exited { usage_microusd: 70 },
                    }
                )
            )
            .is_err()
    );
}

#[test]
fn cancellation_holds_unknown_workers_until_confirmed_exit() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir.path().join("run.db"), &spec());
    let attempt = running(&mut store);
    execute(
        &mut store,
        5,
        1,
        Command::Observe {
            attempt,
            observation: Observation::Unknown,
        },
    );
    execute(&mut store, 6, 1, Command::Cancel);
    assert_eq!(store.state("run-1").unwrap().phase, RunPhase::Cancelling);
    assert_eq!(store.state("run-1").unwrap().active(), 1);
    execute(
        &mut store,
        7,
        2,
        Command::Observe {
            attempt,
            observation: Observation::Exited {
                usage_microusd: 1_200,
            },
        },
    );
    let state = store.state("run-1").unwrap();
    assert_eq!(state.phase, RunPhase::Cancelled);
    assert_eq!(state.committed_microusd(), 1_200);
    assert_eq!(state.active(), 0);
}

#[test]
fn parents_can_wait_and_child_depth_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let mut policy = spec();
    policy.limits.active_max = 1;
    let mut store = open(&dir.path().join("run.db"), &policy);
    let parent = running(&mut store);
    let child_task = post(&mut store, 5);
    execute(
        &mut store,
        6,
        1,
        Command::SetWaiting {
            attempt: parent,
            waiting: true,
        },
    );
    let child = execute(
        &mut store,
        7,
        1,
        Command::Admit {
            task: child_task,
            parent: Some(parent),
            reservation_microusd: 100,
        },
    )
    .receipt;
    assert_eq!(child, Receipt::Attempt(AttemptId(2)));
    assert!(
        store
            .execute(
                "run-1",
                &request(
                    8,
                    1,
                    Command::SetWaiting {
                        attempt: parent,
                        waiting: false,
                    }
                )
            )
            .is_err()
    );
    assert_eq!(store.state("run-1").unwrap().active(), 1);
}

#[test]
fn recursive_workers_cannot_exceed_the_depth_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut policy = spec();
    policy.limits.depth_max = 1;
    let mut store = open(&dir.path().join("run.db"), &policy);
    let parent = running(&mut store);
    let task = post(&mut store, 5);
    assert!(
        store
            .execute(
                "run-1",
                &request(
                    6,
                    1,
                    Command::Admit {
                        task,
                        parent: Some(parent),
                        reservation_microusd: 100,
                    }
                )
            )
            .is_err()
    );
}

#[test]
fn second_generation_is_also_subject_to_the_depth_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir.path().join("run.db"), &spec());
    let parent = running(&mut store);
    let child_task = post(&mut store, 5);
    execute(
        &mut store,
        6,
        1,
        Command::SetWaiting {
            attempt: parent,
            waiting: true,
        },
    );
    execute(
        &mut store,
        7,
        1,
        Command::Admit {
            task: child_task,
            parent: Some(parent),
            reservation_microusd: 100,
        },
    );
    execute(
        &mut store,
        9,
        1,
        Command::BeginLaunch {
            attempt: AttemptId(2),
        },
    );
    execute(
        &mut store,
        10,
        1,
        Command::Observe {
            attempt: AttemptId(2),
            observation: Observation::Live {
                session_id: "child".into(),
            },
        },
    );
    execute(
        &mut store,
        11,
        1,
        Command::SetWaiting {
            attempt: AttemptId(2),
            waiting: true,
        },
    );
    let grandchild = post(&mut store, 12);
    assert!(
        store
            .execute(
                "run-1",
                &request(
                    13,
                    1,
                    Command::Admit {
                        task: grandchild,
                        parent: Some(AttemptId(2)),
                        reservation_microusd: 100,
                    }
                )
            )
            .is_err()
    );
}

#[test]
fn concurrent_controllers_cannot_spend_the_same_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.db");
    let mut policy = spec();
    policy.limits.active_max = 1;
    let mut store = open(&path, &policy);
    let first = post(&mut store, 1);
    let second = post(&mut store, 2);
    let handles: Vec<_> = [first, second]
        .into_iter()
        .enumerate()
        .map(|(index, task)| {
            let path = path.clone();
            std::thread::spawn(move || {
                let mut store = RunStore::open(&path).unwrap();
                store
                    .execute(
                        "run-1",
                        &request(
                            10 + index as u32,
                            1,
                            Command::Admit {
                                task,
                                parent: None,
                                reservation_microusd: 100,
                            },
                        ),
                    )
                    .is_ok()
            })
        })
        .collect();
    let successes = handles
        .into_iter()
        .map(|handle| u32::from(handle.join().unwrap()))
        .sum::<u32>();
    assert_eq!(successes, 1);
    assert_eq!(store.state("run-1").unwrap().active(), 1);
}

#[test]
fn terminal_capacity_survives_exhausted_ordinary_commands() {
    let dir = tempfile::tempdir().unwrap();
    let mut policy = spec();
    policy.limits.commands_max = 4;
    let mut store = open(&dir.path().join("run.db"), &policy);
    let attempt = running(&mut store);
    assert!(
        store
            .execute("run-1", &request(5, 1, Command::Pause))
            .is_err()
    );
    execute(&mut store, 6, 1, Command::Cancel);
    execute(
        &mut store,
        7,
        1,
        Command::Observe {
            attempt,
            observation: Observation::Exited { usage_microusd: 50 },
        },
    );
    assert_eq!(store.state("run-1").unwrap().phase, RunPhase::Cancelled);
}

#[test]
fn corrupt_receipts_and_oversized_values_are_refused_on_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.db");
    let mut store = open(&path, &spec());
    post(&mut store, 1);
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "UPDATE swarm_commands SET entry = replace(entry, '\"Task\":1', '\"Task\":9')",
            [],
        )
        .unwrap();
    assert!(matches!(store.state("run-1"), Err(Error::Corrupt(_))));
    connection
        .execute(
            "UPDATE swarm_commands SET entry = ?1",
            ["x".repeat(REQUEST_BYTES_MAX * 2)],
        )
        .unwrap();
    assert!(matches!(store.state("run-1"), Err(Error::Corrupt(_))));
}

#[test]
fn pause_only_stops_admission_and_current_workers_can_report() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir.path().join("run.db"), &spec());
    let attempt = running(&mut store);
    execute(&mut store, 5, 2, Command::Pause);
    execute(&mut store, 6, 2, Command::Renew { attempt });
    assert!(
        store
            .execute(
                "run-1",
                &request(
                    7,
                    2,
                    Command::Post {
                        brief: "more work".into(),
                        dependencies: vec![],
                    }
                )
            )
            .is_err()
    );
    execute(
        &mut store,
        8,
        2,
        Command::Submit {
            attempt,
            evidence: "evidence".into(),
        },
    );
    execute(
        &mut store,
        9,
        2,
        Command::Observe {
            attempt,
            observation: Observation::Exited { usage_microusd: 20 },
        },
    );
    execute(&mut store, 10, 2, Command::Accept { attempt });
    assert!(store.state("run-1").unwrap().tasks[&TaskId(1)].is_accepted);
}

#[test]
fn recovery_preserves_session_identity_and_refuses_reusing_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir.path().join("run.db"), &spec());
    let attempt = running(&mut store);
    execute(
        &mut store,
        5,
        1,
        Command::Observe {
            attempt,
            observation: Observation::Unknown,
        },
    );
    assert!(
        store
            .execute(
                "run-1",
                &request(
                    6,
                    1,
                    Command::Observe {
                        attempt,
                        observation: Observation::Live {
                            session_id: "impostor".into()
                        },
                    }
                )
            )
            .is_err()
    );
    execute(
        &mut store,
        7,
        1,
        Command::Observe {
            attempt,
            observation: Observation::Exited { usage_microusd: 20 },
        },
    );
    let task = post(&mut store, 8);
    let second = admit(&mut store, 9, task, 1);
    execute(&mut store, 10, 1, Command::BeginLaunch { attempt: second });
    assert!(
        store
            .execute(
                "run-1",
                &request(
                    11,
                    1,
                    Command::Observe {
                        attempt: second,
                        observation: Observation::Live {
                            session_id: "native-1".into()
                        },
                    }
                )
            )
            .is_err()
    );
}

#[test]
fn spending_deadlines_and_text_limits_fail_without_mutating_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut policy = spec();
    policy.limits.spend_microusd_max = 100;
    let mut store = open(&dir.path().join("run.db"), &policy);
    let task = post(&mut store, 1);
    admit(&mut store, 2, task, 1);
    let second = post(&mut store, 3);
    let before = store.state("run-1").unwrap();
    for request in [
        request(
            4,
            1,
            Command::Admit {
                task: second,
                parent: None,
                reservation_microusd: 1,
            },
        ),
        request(
            4,
            1_000,
            Command::BeginLaunch {
                attempt: AttemptId(1),
            },
        ),
        request(4, 0, Command::Pause),
        request(
            4,
            1,
            Command::Post {
                brief: "x".repeat(TEXT_BYTES_MAX + 1),
                dependencies: vec![],
            },
        ),
    ] {
        assert!(store.execute("run-1", &request).is_err());
        assert_eq!(store.state("run-1").unwrap(), before);
    }
}

#[test]
fn failed_journal_append_exposes_no_launch_and_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.db");
    let mut store = open(&path, &spec());
    let task = post(&mut store, 1);
    let attempt = admit(&mut store, 2, task, 1);
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER fail_append BEFORE INSERT ON swarm_commands
         BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;",
        )
        .unwrap();
    assert!(
        store
            .execute("run-1", &request(3, 1, Command::BeginLaunch { attempt }))
            .is_err()
    );
    assert_eq!(
        store.state("run-1").unwrap().attempts[&attempt].phase,
        AttemptPhase::Reserved
    );
    connection
        .execute_batch("DROP TRIGGER fail_append")
        .unwrap();
    let launch = execute(&mut store, 3, 1, Command::BeginLaunch { attempt });
    assert!(!launch.is_duplicate);
}

#[test]
fn dependency_readiness_and_reserved_cancellation_are_explicit() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir.path().join("run.db"), &spec());
    let first = post(&mut store, 1);
    let dependent = execute(
        &mut store,
        2,
        1,
        Command::Post {
            brief: "synthesize".into(),
            dependencies: vec![first],
        },
    )
    .receipt;
    assert_eq!(dependent, Receipt::Task(TaskId(2)));
    assert!(
        store
            .execute(
                "run-1",
                &request(
                    3,
                    1,
                    Command::Admit {
                        task: TaskId(2),
                        parent: None,
                        reservation_microusd: 100,
                    }
                )
            )
            .is_err()
    );
    assert!(
        store
            .execute(
                "run-1",
                &request(
                    4,
                    1,
                    Command::Post {
                        brief: "cycle".into(),
                        dependencies: vec![TaskId(3)],
                    }
                )
            )
            .is_err()
    );
    admit(&mut store, 5, first, 1);
    execute(&mut store, 6, 1, Command::Cancel);
    let state = store.state("run-1").unwrap();
    assert_eq!(state.phase, RunPhase::Cancelled);
    assert_eq!(state.active(), 0);
    assert_eq!(state.committed_microusd(), 0);
}

#[test]
fn invalid_limits_and_future_format_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.db");
    let mut store = RunStore::open(&path).unwrap();
    let mut policy = spec();
    policy.limits.active_max = 0;
    assert!(store.create(&policy).is_err());
    policy = spec();
    policy.limits.starts_max = STARTS_MAX + 1;
    assert!(store.create(&policy).is_err());
    store.create(&spec()).unwrap();
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "UPDATE swarm_runs SET spec = replace(spec, '\"version\":1', '\"version\":2')",
            [],
        )
        .unwrap();
    assert!(matches!(store.state("run-1"), Err(Error::Corrupt(_))));
}

#[test]
fn uncertain_waiting_parents_regain_capacity_until_exit() {
    let dir = tempfile::tempdir().unwrap();
    let mut policy = spec();
    policy.limits.active_max = 1;
    let mut store = open(&dir.path().join("run.db"), &policy);
    let parent = running(&mut store);
    let task = post(&mut store, 5);
    execute(
        &mut store,
        6,
        1,
        Command::SetWaiting {
            attempt: parent,
            waiting: true,
        },
    );
    admit(&mut store, 7, task, 1);
    execute(
        &mut store,
        8,
        1,
        Command::Observe {
            attempt: parent,
            observation: Observation::Unknown,
        },
    );
    let state = store.state("run-1").unwrap();
    assert_eq!(state.active(), 2);
    assert_eq!(state.committed_microusd(), 200);
    assert!(
        store
            .execute(
                "run-1",
                &request(
                    9,
                    101,
                    Command::Admit {
                        task,
                        parent: None,
                        reservation_microusd: 100,
                    }
                )
            )
            .is_err()
    );
}

#[test]
fn actual_spend_overflow_cannot_reopen_admission() {
    let dir = tempfile::tempdir().unwrap();
    let mut policy = spec();
    policy.limits.spend_microusd_max = u64::MAX;
    let mut store = open(&dir.path().join("run.db"), &policy);
    let attempt = running(&mut store);
    execute(
        &mut store,
        5,
        1,
        Command::Observe {
            attempt,
            observation: Observation::Exited {
                usage_microusd: u64::MAX,
            },
        },
    );
    assert!(
        store
            .execute(
                "run-1",
                &request(
                    6,
                    1,
                    Command::Admit {
                        task: TaskId(1),
                        parent: None,
                        reservation_microusd: 1,
                    }
                )
            )
            .is_err()
    );
    assert_eq!(store.state("run-1").unwrap().committed_microusd(), u64::MAX);
}
