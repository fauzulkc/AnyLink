//! Native Docker Engine API layer for AnyLink.
//!
//! Exposes the async [`DockerBackend`] trait with both [`BollardClient`]
//! (native Unix socket / Windows named pipe) and [`FakeDockerBackend`]
//! (zero-Docker unit testing), strict cgroup/port validation in [`cgroups`],
//! and typed lifecycle event streams in [`events`].

pub mod backend;
pub mod bollard_client;
pub mod cgroups;
pub mod error;
pub mod events;
pub mod fake;

pub use backend::{
    BoxFuture, ContainerCreateSpec, ContainerInspectInfo, DockerBackend, DockerInfo, ExecOutput,
    ExecRequest, LogsOptions, MountInfo, NetworkCreateSpec, NetworkInfo, VolumeInfo,
};
pub use bollard_client::BollardClient;
pub use cgroups::{
    CgroupLimits, PortMapping, ResolvedCgroups, loopback_ssh_port_mapping, parse_cpus,
    parse_memory_bytes, parse_pids_limit, parse_port_binding, parse_storage_opt, resolve_cgroups,
    validate_volume_spec,
};
pub use error::{DockerError, Result, is_ipam_overlap_message};
pub use events::{
    ContainerEventFilter, ContainerLifecycleEvent, EventStream, LifecycleEventKind,
    parse_bollard_event,
};
pub use fake::{FakeDockerBackend, FakeExecHandler, UploadedTar};
