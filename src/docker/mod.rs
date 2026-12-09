mod build;
mod daemon;
mod home_admission;
pub(crate) mod home_lease;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod host_guard;
pub use home_lease::{HomeLease, LegacyHomeUse};
mod identity;
mod image;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod managed;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(dead_code)]
mod mount_plan;
mod run;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod selection;
mod versions;

pub use build::{BuildError, BuildRequest, build, build_base, build_request};
pub use daemon::{ProbeError, classify_probe, probe_daemon};
pub use home_admission::{HomeInspectionError, inspection_args};
pub use identity::{HostIdentity, IdentityError, ImageRole, identity_overlay};
pub use image::{
    BASE_IMAGE_REF, ImageInfo, PithosImage, find_image_by_fingerprint, inspect_image,
    inspect_image_id, inspect_local_image_id, list_dangling_pithos_images,
    list_tagged_pithos_images, refresh_base_image, remove_image, tag_image,
};
pub use managed::image_cache as managed_image_cache;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use managed::probes::{
    AppInputs, AppLogs, AppState, BrowserInputs, GatewayInputs, HomeRejection, PI_EXTENSION,
    PiBrowser, PiInputs, PostgresInputs, ProbeError as OwnedProbeError, RunNetwork,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use managed::{AppBuild, PostgresImage};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use managed::{
    BuildStep, ImmutableImageId, ManagedDocker, PreflightChildState, PreflightError,
    ReadOnlyPreflight, VolumeName,
};
pub mod workspace;
#[cfg(test)]
pub(crate) use managed::{
    FrozenHostSelection, GeneratedInfoFixture, ManagedInitialization, PreparedManagedDocker,
};
pub use run::{
    RunEnvironment, RunError, RunRequest, run, run_pi_request, run_request, stage_run_directory,
    stage_run_files, tmux_wrap,
};
#[cfg(test)]
pub(crate) use selection::{CandidateSelection, planned_control_route};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use selection::{DockerSelection, HostDockerSnapshot};
pub use versions::{ExtractError, extract_versions};
