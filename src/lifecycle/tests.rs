//! Deterministic fault injection at actual OS boundaries, with real children.
use super::*;

fn settle(supervisor: &mut Supervisor) -> Report {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Poll::Finished(report) = supervisor.poll() {
            return report;
        }
        assert!(Instant::now() < deadline, "real child failed to settle");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn finite_input_drains_concurrent_output_and_delivers_all_bytes() {
    let limits = Limits {
        bytes_per_tick: 4096,
        retained_bytes_per_stream: 512 * 1024,
        ..Limits::default()
    };
    let mut supervisor = Supervisor::new(limits, Shutdown::new()).unwrap();
    let payload = (0..256 * 1024).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let report = supervisor
        .execute_with_input(&mut Command::new("/bin/cat"), payload.clone())
        .unwrap();
    assert!(matches!(report.outcome,Outcome::Exited(status) if status.success()));
    assert!(report.input.is_complete());
    assert_eq!(report.stdout.raw_bytes(), &payload);
    assert!(report.stdout.is_complete() && report.stderr.is_complete());
}

#[test]
fn finite_input_failure_and_deadline_leave_positive_reap_but_not_delivery() {
    for (script, reason) in [
        ("exec 0<&-; sleep 2", StopReason::IoFailure),
        ("sleep 2", StopReason::RuntimeDeadline),
    ] {
        let limits = Limits {
            runtime: Duration::from_millis(150),
            term_grace: Duration::from_millis(5),
            ..Limits::default()
        };
        let mut supervisor = Supervisor::new(limits, Shutdown::new()).unwrap();
        let started = Instant::now();
        let report = supervisor
            .execute_with_input(
                Command::new("/bin/sh").args(["-c", script]),
                vec![0; 1024 * 1024],
            )
            .unwrap();
        assert!(
            matches!(report.outcome,Outcome::Stopped{reason:actual,..} if actual==reason),
            "{report:?}"
        );
        assert!(!report.input.is_complete());
        assert!(!supervisor.is_in_flight());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

#[test]
fn finite_input_cancellation_and_setup_failure_close_owned_writer() {
    for fail_setup in [false, true] {
        let shutdown = Shutdown::new();
        let mut supervisor = Supervisor::new(
            Limits {
                term_grace: Duration::from_millis(5),
                ..Limits::default()
            },
            shutdown.clone(),
        )
        .unwrap();
        let mut cmd = Command::new("/bin/cat");
        if fail_setup {
            assert!(matches!(
                supervisor.start_input(&mut cmd, InputMode::Finite(vec![1; 4096]), |_| Err(
                    io::ErrorKind::PermissionDenied.into()
                )),
                Err(Error::Setup(_))
            ));
        } else {
            supervisor
                .start_with_input(&mut cmd, vec![1; 4096])
                .unwrap();
            shutdown.request(ShutdownReason::Requested);
        }
        assert!(supervisor.is_in_flight());
        let report = settle(&mut supervisor);
        assert!(!report.input.is_complete());
        assert!(
            matches!(report.outcome,Outcome::Stopped{reason,..} if reason==if fail_setup{StopReason::SetupFailure}else{StopReason::Shutdown(ShutdownReason::Requested)})
        );
    }
}

#[test]
fn held_input_stays_open_beyond_finite_deadline_and_closes_only_on_request() {
    let limits = Limits {
        runtime: Duration::from_millis(50),
        ..Limits::default()
    };
    let mut supervisor = Supervisor::new(limits, Shutdown::new()).unwrap();
    supervisor
        .start_with_held_input(Command::new("/bin/sh").args(["-c", "cat; printf closed"]))
        .unwrap();
    let deadline = Instant::now() + Duration::from_millis(125);
    while Instant::now() < deadline {
        assert!(matches!(supervisor.poll(), Poll::Running));
        std::thread::sleep(Duration::from_millis(5));
    }
    supervisor.close_held_input().unwrap();
    let report = settle(&mut supervisor);
    assert!(matches!(report.outcome,Outcome::Exited(status) if status.success()));
    assert!(report.input.is_complete());
    assert_eq!(report.stdout.raw_bytes(), b"closed");
}

#[test]
fn held_input_eof_is_not_extended_or_inherited_by_unrelated_child() {
    let limits = Limits {
        runtime: Duration::from_millis(150),
        term_grace: Duration::from_millis(5),
        ..Limits::default()
    };
    let mut holder = Supervisor::new(limits, Shutdown::new()).unwrap();
    holder
        .start_with_held_input(&mut Command::new("/bin/cat"))
        .unwrap();
    let shutdown = Shutdown::new();
    let mut other = Supervisor::new(Limits::default(), shutdown.clone()).unwrap();
    other.start(Command::new("/bin/sleep").arg("5")).unwrap();
    holder.close_held_input().unwrap();
    let original = holder.flight.as_ref().unwrap().runtime_at;
    holder.close_held_input().unwrap();
    assert_eq!(holder.flight.as_ref().unwrap().runtime_at, original);
    let report = settle(&mut holder);
    shutdown.request(ShutdownReason::Requested);
    let _ = settle(&mut other);
    assert!(matches!(report.outcome,Outcome::Exited(status) if status.success()));
    assert!(report.input.is_complete());
}

#[test]
fn held_input_early_exit_and_ignored_eof_are_not_successful_lifetimes() {
    let limits = Limits {
        runtime: Duration::from_millis(75),
        term_grace: Duration::from_millis(5),
        ..Limits::default()
    };
    let mut holder = Supervisor::new(limits, Shutdown::new()).unwrap();
    holder
        .start_with_held_input(&mut Command::new("/usr/bin/true"))
        .unwrap();
    let report = settle(&mut holder);
    assert!(matches!(report.outcome,Outcome::Exited(status) if status.success()));
    assert!(!report.input.is_complete());
    assert!(matches!(
        holder.close_held_input(),
        Err(Error::InvalidInputState)
    ));
    holder
        .start_with_held_input(Command::new("/bin/sleep").arg("5"))
        .unwrap();
    holder.close_held_input().unwrap();
    let report = settle(&mut holder);
    assert!(matches!(
        report.outcome,
        Outcome::Stopped {
            reason: StopReason::RuntimeDeadline,
            ..
        }
    ));
    assert!(report.input.is_complete());
}

#[test]
fn held_input_reap_uncertainty_retains_child_and_never_invents_requested_eof() {
    let limits = Limits {
        term_grace: Duration::from_millis(1),
        reap_timeout: Duration::from_millis(1),
        ..Limits::default()
    };
    let mut holder = Supervisor::new(limits, Shutdown::new()).unwrap();
    holder
        .start_with_held_input(&mut Command::new("/bin/cat"))
        .unwrap();
    assert!(holder.healthy_held_input());
    holder.poll_with_wait(|_| Err(io::Error::from_raw_os_error(libc::ECHILD)));
    let healthy_after_wait_error = holder.healthy_held_input();
    std::thread::sleep(Duration::from_millis(20));
    let unresolved = holder.poll_with_wait(|_| Ok(None));
    let retained = holder.is_in_flight();
    let report = settle(&mut holder);
    assert!(matches!(unresolved, Poll::UnresolvedReaping(_)) && retained);
    assert!(matches!(
        report.outcome,
        Outcome::Stopped {
            reason: StopReason::IoFailure,
            ..
        }
    ));
    assert!(report.wait_error && !report.input.is_complete());
    assert!(
        !healthy_after_wait_error,
        "retained stopping client must not count as healthy"
    );
}

#[test]
fn finite_input_limits_and_redaction_are_explicit() {
    let limits = Limits {
        retained_bytes_per_stream: 4,
        ..Limits::default()
    };
    let mut supervisor = Supervisor::new(limits, Shutdown::new()).unwrap();
    assert!(matches!(
        supervisor.start_with_input(&mut Command::new("/bin/cat"), vec![0; MAX_INPUT + 1]),
        Err(Error::InvalidLimits)
    ));
    assert!(!supervisor.is_in_flight());
    let mut overallocated = Vec::with_capacity(MAX_INPUT + 1);
    overallocated.push(1);
    let result = supervisor.start_with_input(&mut Command::new("/bin/cat"), overallocated);
    if supervisor.is_in_flight() {
        let _ = settle(&mut supervisor);
    }
    assert!(matches!(result, Err(Error::InvalidLimits)));
    supervisor
        .start_with_input(
            &mut Command::new("/bin/cat"),
            b"finite-secret-fixture".to_vec(),
        )
        .unwrap();
    assert!(!format!("{supervisor:?}").contains("finite-secret-fixture"));
    let report = settle(&mut supervisor);
    assert!(report.input.is_complete() && report.stdout.truncated && !report.stdout.is_complete());
    assert!(!format!("{report:?}").contains("fini"));
}

#[test]
fn test_shutdown_after_reaping_never_signals_old_group() {
    let shutdown = Shutdown::new();
    let limits = Limits {
        drain_timeout: Duration::from_secs(1),
        ..Limits::default()
    };
    let mut supervisor = Supervisor::new(limits, shutdown.clone()).unwrap();
    supervisor
        .start(
            Command::new("/bin/sh").args(["-c", "(sleep 0.2; printf late) & printf early; exit 0"]),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while supervisor.flight.as_ref().unwrap().status.is_none() {
        assert!(matches!(supervisor.poll(), Poll::Running));
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    shutdown.request(ShutdownReason::Interrupt);
    let report = settle(&mut supervisor);
    assert!(matches!(report.outcome, Outcome::Exited(status) if status.success()));
    assert_eq!(report.stdout.raw_bytes(), b"earlylate");
    assert!(report.stdout.is_complete() && report.stderr.is_complete());
}

#[test]
fn test_wait_error_quarantines_identity_and_reports_unresolved() {
    let limits = Limits {
        term_grace: Duration::from_millis(1),
        reap_timeout: Duration::from_millis(1),
        ..Limits::default()
    };
    let mut supervisor = Supervisor::new(limits, Shutdown::new()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("not-signalled");
    supervisor
        .start(
            Command::new("/bin/sh")
                .args(["-c", "sleep 0.1; : > \"$1\"", "fixture"])
                .arg(&marker),
        )
        .unwrap();
    supervisor.poll_with_wait(|_| Err(io::Error::from_raw_os_error(libc::ECHILD)));
    std::thread::sleep(Duration::from_millis(20));
    let result = supervisor.poll_with_wait(|_| Ok(None));
    let report = settle(&mut supervisor);
    assert!(
        matches!(
            result,
            Poll::UnresolvedReaping(Report {
                outcome: Outcome::UnresolvedReaping {
                    reason: StopReason::IoFailure
                },
                ..
            })
        ),
        "{result:?}"
    );
    assert!(
        matches!(report.outcome, Outcome::Stopped { reason: StopReason::IoFailure, status } if status.success())
    );
    assert!(
        marker.exists(),
        "uncertain identity must never be signalled again"
    );
}

#[test]
fn test_setup_failure_keeps_handles_and_initiates_shutdown() {
    let limits = Limits {
        term_grace: Duration::from_millis(10),
        ..Limits::default()
    };
    let mut supervisor = Supervisor::new(limits, Shutdown::new()).unwrap();
    let started = Instant::now();
    let error = supervisor
        .start_with_setup(Command::new("/bin/sleep").arg("2"), |flight| {
            // Fail stderr setup only, after a real successful stdout fcntl.
            flight.stdout.nonblocking()?;
            Err(io::ErrorKind::PermissionDenied.into())
        })
        .unwrap_err();
    let retained = supervisor.is_in_flight();
    let busy = supervisor.start(&mut Command::new("/usr/bin/true"));
    let report = settle(&mut supervisor);
    assert!(
        matches!(
            report.outcome,
            Outcome::Stopped {
                reason: StopReason::SetupFailure,
                ..
            }
        ),
        "{:?}",
        report.outcome
    );
    assert!(matches!(
        error,
        Error::Setup(io::ErrorKind::PermissionDenied)
    ));
    assert!(retained && matches!(busy, Err(Error::Busy)));
    assert!(report.stdout.read_error && report.stderr.read_error);
    assert!(!report.stdout.eof && !report.stderr.eof);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn test_unresolved_wait_retains_child_and_blocks_new_work_until_reaped() {
    let shutdown = Shutdown::new();
    let limits = Limits {
        term_grace: Duration::from_millis(1),
        reap_timeout: Duration::from_millis(1),
        ..Limits::default()
    };
    let mut supervisor = Supervisor::new(limits, shutdown.clone()).unwrap();
    supervisor
        .start(Command::new("/bin/sleep").arg("2"))
        .unwrap();
    shutdown.request(ShutdownReason::Requested);
    supervisor.poll_with_wait(|_| Ok(None));
    std::thread::sleep(Duration::from_millis(20));
    // Simulate a kernel that cannot yet reap, not a fake supervisor/state mutation.
    let result = supervisor.poll_with_wait(|_| Ok(None));
    let retained = supervisor.is_in_flight();
    let start = supervisor.start(&mut Command::new("/usr/bin/true"));
    let final_report = settle(&mut supervisor); // real try_wait, including on Red
    assert!(
        matches!(
            result,
            Poll::UnresolvedReaping(Report {
                outcome: Outcome::UnresolvedReaping {
                    reason: StopReason::Shutdown(ShutdownReason::Requested)
                },
                ..
            })
        ),
        "{result:?}"
    );
    assert!(retained);
    assert!(matches!(start, Err(Error::Busy)));
    assert!(matches!(final_report.outcome, Outcome::Stopped { .. }));
    assert!(!supervisor.is_in_flight());
}
