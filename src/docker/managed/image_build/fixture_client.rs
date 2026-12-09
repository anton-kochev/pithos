//! Local single-consumer build-client ownership exercise. No real builder
//! execution, image admission, or production dispatch authority.

use super::{
    AppBuild, ManagedDocker, PreflightError, app_build_identity, build_command, stage_active_app,
};
use crate::{
    lifecycle::{Error, Outcome, Report},
    worktree_trust::admission::{LocalStageOwner, SettlementOutcome},
};
use std::{fs, os::unix::fs::OpenOptionsExt, path::Path};

enum Phase {
    StageOnly,
    NeverDispatched,
    Called,
    NoExec(Error),
    Reaped(Report),
    Indeterminate,
}

thread_local! {
    static AFTER_BARRIER: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static FAIL_SETUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(in crate::docker::managed) fn after_fixture_client_barrier(hook: impl FnOnce() + 'static) {
    AFTER_BARRIER.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

pub(in crate::docker::managed) fn fail_fixture_client_setup() {
    FAIL_SETUP.with(|flag| flag.set(true));
}

pub(in crate::docker::managed) struct FixtureBuildFlight {
    owner: LocalStageOwner,
    phase: Phase,
}

impl FixtureBuildFlight {
    pub(in crate::docker::managed) fn claim(&self) -> &str {
        self.owner.claim()
    }

    pub(in crate::docker::managed) fn report(&self) -> Option<&Report> {
        match &self.phase {
            Phase::Reaped(report) => Some(report),
            _ => None,
        }
    }

    pub(in crate::docker::managed) fn record_reap(&mut self, report: Report) {
        if matches!(self.phase, Phase::Called) {
            self.phase = if matches!(report.outcome, Outcome::Exited(_) | Outcome::Stopped { .. }) {
                Phase::Reaped(report)
            } else {
                Phase::Indeterminate
            };
        }
        // A later observation cannot replace retained positive closure
        // evidence. The fixture also reserves the build lane until settlement.
    }
}

pub(in crate::docker::managed) fn start_fixture_app_build(
    docker: &mut ManagedDocker,
    inputs: AppBuild<'_>,
    staging_root: &Path,
) -> Result<(), PreflightError> {
    if docker.fixture_build.is_some() || docker.has_child() || docker.build_stage.is_some() {
        return Err(PreflightError::ChildPending);
    }
    let (labels, tag) = app_build_identity(&inputs);
    let (owner, recipe) = match stage_active_app(docker, inputs, staging_root) {
        Ok(prepared) => prepared,
        Err(failure) => {
            if let Some(owner) = failure.retained {
                docker.fixture_build = Some(Box::new(FixtureBuildFlight {
                    owner: *owner,
                    phase: Phase::StageOnly,
                }));
            }
            return Err(failure.error);
        }
    };
    let stage = staging_root.join(format!("pithos-image-{}", owner.claim()));
    // Keep the owner before any subsequent fallible work. No inactive
    // TempDir slot can remove this stage while the client is retained.
    docker.fixture_build = Some(Box::new(FixtureBuildFlight {
        owner,
        phase: Phase::StageOnly,
    }));
    let iid = stage.join("image.iid");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&iid)
        .map_err(|_| PreflightError::Unavailable)?;
    let mut command = build_command(docker, &stage, &recipe, &iid, &labels, &tag);
    if docker.work_shutdown.is_requested() {
        return Err(PreflightError::Unavailable);
    }
    docker.check_selection()?;
    let flight = docker.fixture_build.as_mut().expect("retained stage");
    flight
        .owner
        .verify_stage()
        .map_err(|_| PreflightError::WorktreeAdmission)?;
    flight.phase = Phase::NeverDispatched;
    flight
        .owner
        .begin_fixture_client()
        .map_err(|_| PreflightError::WorktreeAdmission)?;
    if let Some(hook) = AFTER_BARRIER.take() {
        hook();
    }
    if docker.work_shutdown.is_requested() {
        return Err(PreflightError::Unavailable);
    }
    docker.check_selection()?;
    let flight = docker.fixture_build.as_mut().expect("retained stage");
    flight
        .owner
        .call_fixture_client()
        .map_err(|_| PreflightError::WorktreeAdmission)?;
    flight.phase = Phase::Called;
    let started = if FAIL_SETUP.with(|flag| flag.replace(false)) {
        docker
            .build_supervisor
            .start_with_fixture_setup_failure(&mut command)
    } else {
        docker.build_supervisor.start(&mut command)
    };
    match started {
        Ok(()) => Ok(()),
        Err(Error::Setup(_)) => Err(PreflightError::Unavailable),
        Err(error @ (Error::InvalidLimits | Error::Cancelled(_) | Error::Spawn(_))) => {
            flight.phase = Phase::NoExec(error);
            Err(PreflightError::Unavailable)
        }
        Err(_) => {
            flight.phase = Phase::Indeterminate;
            Err(PreflightError::Unavailable)
        }
    }
}

pub(in crate::docker::managed) fn settle_fixture_app_build(
    docker: &mut ManagedDocker,
) -> Result<SettlementOutcome, PreflightError> {
    let Some(flight) = docker.fixture_build.as_mut() else {
        return Err(PreflightError::InvalidInput);
    };
    // This is not a closure test. Only the retained exact attempt phase below
    // supplies authority; even an idle supervisor may leave stage debt.
    if docker.build_supervisor.is_in_flight() {
        return Err(PreflightError::ChildPending);
    }
    let result = match flight.phase {
        Phase::StageOnly => flight.owner.finish_staging(),
        Phase::NeverDispatched => flight.owner.finish_fixture_without_client(),
        Phase::NoExec(Error::InvalidLimits | Error::Cancelled(_) | Error::Spawn(_)) => {
            flight.owner.finish_fixture_client_no_exec()
        }
        Phase::Reaped(_) => flight.owner.finish_fixture_client_reaped(),
        Phase::Called | Phase::Indeterminate | Phase::NoExec(_) => {
            return Err(PreflightError::WorktreeAdmission);
        }
    }
    .map_err(|_| PreflightError::WorktreeAdmission)?;
    docker.fixture_build = None;
    Ok(result)
}
