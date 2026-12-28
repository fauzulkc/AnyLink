//! Multi-container mesh orchestration, contract bus watching, and native benchmarking.

pub mod archive;
pub mod benchmark;
pub mod error;
pub mod orchestrator;
pub mod schema;
pub mod watcher;

pub use archive::build_tar_from_path;
pub use benchmark::{
    AcceptanceCriteria, BenchmarkEnvironment, BenchmarkOptions, BenchmarkReport, BenchmarkSummary,
    CpuStressResult, HandoffStats, IntegrationTestResult, IoLatencyStats, LatencyBenchmarks,
    LatencyCriterion, MemoryStressResult, PassRateCriterion, QuotaCriterion,
    ResourceQuotaEnforcement, SpinupCriterion, SpinupStats, StorageMetrics, StorageSpeedup,
    StorageThroughputComparison, detect_environment_os, median, percentile, run_benchmark,
};
pub use error::{MeshError, Result};
pub use orchestrator::{
    MeshDownReport, MeshExecReport, MeshHealReport, MeshOrchestrator, MeshStatusReport,
    MeshUpReport, ServiceStatus,
};
pub use schema::{
    ALLOWED_NETWORK_DRIVERS, CommandSpec, ContainerStateEntry, DEFAULT_COLLIDING_SUBNET, MeshState,
    MeshTopology, NetworkConfig, ServiceConfig, SharedVolumeEntry, VolumeConfig, find_mesh_file,
    load_state, load_topology, remove_state, resolve_network_subnet, save_state, state_file_path,
    validate_cidr,
};
pub use watcher::{ContractBusWatcher, ContractEvent, ContractEventKind, is_temp_staging_path};
