use axel_core::{Config, acp, run};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

fn config() -> Config {
    Config {
        executable: PathBuf::from("/usr/bin/python3"),
        arguments: vec![format!("{}/tests/agent.py", env!("CARGO_MANIFEST_DIR"))],
        cwd: PathBuf::from(env!("CARGO_MANIFEST_DIR")),
        environment: vec![("EXPLICIT".into(), "present".into())],
        mcp_servers: vec![],
        startup_timeout: Duration::from_secs(3),
        turn_timeout: Duration::from_secs(3),
        session_timeout: Duration::from_secs(10),
    }
}

#[tokio::test]
async fn sequential_turns_clear_environment_and_deny_permissions() {
    let updates = Arc::new(AtomicU32::new(0));
    let observed = updates.clone();
    run(
        config(),
        move |_| {
            observed.fetch_add(1, Ordering::Relaxed);
            Ok(())
        },
        async |mut session| {
            assert_eq!(session.id().to_string(), "test-session");
            for text in ["hello", "environment", "permission"] {
                assert_eq!(
                    session.prompt(text.into()).await?.stop_reason,
                    acp::StopReason::EndTurn
                );
            }
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!(updates.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn cancellation_waits_for_observed_turn_start() {
    let signal = Arc::new(tokio::sync::Notify::new());
    let observed = signal.clone();
    run(
        config(),
        move |_| {
            observed.notify_one();
            Ok(())
        },
        async |mut session| {
            let cancel = session.cancellation();
            let cancellation = async {
                signal.notified().await;
                cancel.cancel()
            };
            let (response, cancelled) = tokio::join!(session.prompt("sleep".into()), cancellation);
            cancelled?;
            assert_eq!(response?.stop_reason, acp::StopReason::Cancelled);
            Ok(())
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn timeout_invalidates_session() {
    let mut settings = config();
    settings.turn_timeout = Duration::from_millis(20);
    run(
        settings,
        |_| Ok(()),
        async |mut session| {
            let error = session.prompt("sleep".into()).await.unwrap_err();
            assert!(error.to_string().contains("timed out"));
            assert!(
                session
                    .prompt("retry".into())
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("invalidated")
            );
            Ok(())
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn rejects_output_and_consumer_failures() {
    for text in ["oversized", "flood"] {
        let error = run(
            config(),
            |_| Ok(()),
            async |mut session| {
                session.prompt(text.into()).await?;
                Ok(())
            },
        )
        .await
        .unwrap_err();
        assert!(!error.to_string().is_empty());
    }
    let error = run(
        config(),
        |_| anyhow::bail!("inbox full"),
        async |mut session| {
            session.prompt("hello".into()).await?;
            Ok(())
        },
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("inbox full"), "{error:#}");
}

#[tokio::test]
async fn validates_before_spawn_and_does_not_poison_on_bad_input() {
    let mut settings = config();
    settings.executable = "relative".into();
    assert!(run(settings, |_| Ok(()), async |_| Ok(())).await.is_err());
    run(
        config(),
        |_| Ok(()),
        async |mut session| {
            assert!(session.prompt("".into()).await.is_err());
            assert!(
                session
                    .prompt("x".repeat(axel_core::PROMPT_BYTES_MAX + 1))
                    .await
                    .is_err()
            );
            session.prompt("valid".into()).await?;
            Ok(())
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn startup_and_session_deadlines_are_enforced() {
    let mut settings = config();
    settings.arguments.push("--startup-hang".into());
    settings.startup_timeout = Duration::from_millis(100);
    let error = run(
        settings,
        |_| Ok(()),
        async |_| -> anyhow::Result<()> { panic!("startup must not complete") },
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("startup timed out"), "{error:#}");
    let mut settings = config();
    settings.startup_timeout = Duration::from_secs(1);
    settings.turn_timeout = Duration::from_secs(1);
    settings.session_timeout = Duration::from_secs(1);
    let error = run(
        settings,
        |_| Ok(()),
        async |_| std::future::pending::<anyhow::Result<()>>().await,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("session timed out"), "{error:#}");
}

#[tokio::test]
async fn dropped_prompt_cannot_be_retried() {
    let signal = Arc::new(tokio::sync::Notify::new());
    let observed = signal.clone();
    run(
        config(),
        move |_| {
            observed.notify_one();
            Ok(())
        },
        async |mut session| {
            {
                let prompt = session.prompt("sleep".into());
                tokio::pin!(prompt);
                tokio::select! {
                    _ = signal.notified() => {},
                    _ = &mut prompt => panic!("peer waits for cancellation"),
                }
            }
            assert!(
                session
                    .prompt("retry".into())
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("invalidated")
            );
            Ok(())
        },
    )
    .await
    .unwrap();
}

#[test]
fn session_future_can_run_on_a_multithreaded_executor() {
    fn assert_send(_: impl Send) {}
    assert_send(run(
        config(),
        |_| Ok(()),
        async |mut session| {
            session.prompt("hello".into()).await?;
            Ok(())
        },
    ));
}
