//! Bi-directional transpiler between Docker Compose, Kubernetes YAML, and AnyLink `mesh.json`.

pub mod compose;
pub mod env;
pub mod error;
pub mod k8s;
pub mod model;
pub mod units;

use std::path::Path;

pub use compose::{
    ComposeBuild, ComposeCommand, ComposeDependsOn, ComposeDeploy, ComposeEnv, ComposeEnvFile,
    ComposeFile, ComposeNamedVolume, ComposeNetworkDef, ComposePortEntry, ComposeResourceLimits,
    ComposeResources, ComposeService, ComposeServiceNetworks, ComposeVolumeEntry,
};
pub use env::{
    UnresolvedMode, interpolate, interpolate_with_mode, load_env_files, parse_dotenv,
    parse_env_file,
};
pub use error::{Result, TranspileError};
pub use model::{
    BuildSpec, DependsOnSpec, EnvFileEntry, HealthcheckSpec, HealthcheckTest, HostLink,
    MeshManifest, MeshNetwork, MeshService, MeshVolume,
};
pub use units::{
    format_cpu, memory_to_k8s_mi, parse_k8s_cpu, parse_k8s_memory, parse_k8s_memory_bytes,
    parse_k8s_memory_strict,
};

/// Configuration options for [`ManifestTranspiler`].
#[derive(Debug, Clone)]
pub struct TranspilerOptions {
    /// Convert host bind-mounts into isolated ext4 named volumes (default: `true`).
    pub optimize_volumes: bool,
    /// Record host-link metadata (`host_links`) when converting bind-mounts to ext4 volumes
    /// so AnyLink can bridge the host directory back in (`--link-host`).
    pub link_host: bool,
    /// Fallback base image when a service omits `image`.
    pub default_base_image: String,
}

impl Default for TranspilerOptions {
    fn default() -> Self {
        Self {
            optimize_volumes: true,
            link_host: false,
            default_base_image: "python:3.12-alpine".to_string(),
        }
    }
}

/// Core bi-directional transpilation engine between Docker Compose / Kubernetes YAML
/// and AnyLink `mesh.json`.
#[derive(Debug, Clone)]
pub struct ManifestTranspiler {
    options: TranspilerOptions,
}

impl Default for ManifestTranspiler {
    fn default() -> Self {
        Self::new()
    }
}

impl ManifestTranspiler {
    /// Creates a new transpiler with default options (`optimize_volumes = true`).
    pub fn new() -> Self {
        Self {
            options: TranspilerOptions::default(),
        }
    }

    /// Creates a transpiler with explicit [`TranspilerOptions`].
    pub fn with_options(options: TranspilerOptions) -> Self {
        Self { options }
    }

    /// Enables or disables bind-mount -> ext4 named volume optimization.
    pub fn optimize_volumes(mut self, optimize: bool) -> Self {
        self.options.optimize_volumes = optimize;
        self
    }

    /// Enables or disables `--link-host` host-link metadata emission.
    pub fn link_host(mut self, link_host: bool) -> Self {
        self.options.link_host = link_host;
        self
    }

    /// Overrides the fallback base image when a service omits `image`.
    pub fn default_base_image(mut self, image: impl Into<String>) -> Self {
        self.options.default_base_image = image.into();
        self
    }

    /// Returns the active [`TranspilerOptions`].
    pub fn options(&self) -> &TranspilerOptions {
        &self.options
    }

    /// Transpiles a Docker Compose YAML string into a [`MeshManifest`].
    pub fn compose_to_mesh(&self, compose_yaml: &str, project_name: &str) -> Result<MeshManifest> {
        compose::compose_to_mesh(compose_yaml, project_name, &self.options, None)
    }

    /// Transpiles a Docker Compose YAML string, resolving `.env` and `env_file` paths
    /// relative to `base_dir`.
    pub fn compose_to_mesh_with_base_dir(
        &self,
        compose_yaml: &str,
        project_name: &str,
        base_dir: Option<&Path>,
    ) -> Result<MeshManifest> {
        compose::compose_to_mesh(compose_yaml, project_name, &self.options, base_dir)
    }

    /// Transpiles an already-parsed [`ComposeFile`] into a [`MeshManifest`].
    pub fn compose_file_to_mesh(
        &self,
        compose: ComposeFile,
        project_name: &str,
        base_dir: Option<&Path>,
    ) -> Result<MeshManifest> {
        compose::compose_file_to_mesh(compose, project_name, &self.options, base_dir)
    }

    /// Exports a [`MeshManifest`] to a [`ComposeFile`].
    pub fn mesh_to_compose(&self, mesh: &MeshManifest) -> Result<ComposeFile> {
        compose::mesh_to_compose(mesh)
    }

    /// Exports a [`MeshManifest`] to a Docker Compose YAML string.
    pub fn mesh_to_compose_yaml(&self, mesh: &MeshManifest) -> Result<String> {
        compose::mesh_to_compose_yaml(mesh)
    }

    /// Transpiles a multi-document Kubernetes YAML string into a [`MeshManifest`].
    pub fn kubernetes_to_mesh(&self, k8s_yaml: &str, project_name: &str) -> Result<MeshManifest> {
        k8s::kubernetes_to_mesh(k8s_yaml, project_name, &self.options)
    }

    /// Transpiles parsed Kubernetes YAML documents into a [`MeshManifest`].
    pub fn kubernetes_docs_to_mesh(
        &self,
        docs: &[serde_yaml_ng::Value],
        project_name: &str,
    ) -> Result<MeshManifest> {
        k8s::kubernetes_docs_to_mesh(docs, project_name, &self.options)
    }

    /// Exports a [`MeshManifest`] to Kubernetes YAML documents (`Deployment` + `Service`).
    pub fn mesh_to_kubernetes(&self, mesh: &MeshManifest) -> Result<Vec<serde_yaml_ng::Value>> {
        k8s::mesh_to_kubernetes(mesh, &self.options)
    }

    /// Exports a [`MeshManifest`] to a multi-document Kubernetes YAML string.
    pub fn mesh_to_kubernetes_yaml(&self, mesh: &MeshManifest) -> Result<String> {
        k8s::mesh_to_kubernetes_yaml(mesh, &self.options)
    }

    /// Reads a Docker Compose file, transpiles it, and writes `mesh.json`.
    pub fn transpile_compose_file_to_mesh(
        &self,
        input: &Path,
        output: &Path,
    ) -> Result<MeshManifest> {
        let content = std::fs::read_to_string(input).map_err(|e| TranspileError::io(input, e))?;
        let project_name = input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("mesh_project");
        let mesh = self.compose_to_mesh_with_base_dir(&content, project_name, input.parent())?;
        write_json(output, &mesh)?;
        Ok(mesh)
    }

    /// Reads a Kubernetes YAML file, transpiles it, and writes `mesh.json`.
    pub fn transpile_k8s_file_to_mesh(&self, input: &Path, output: &Path) -> Result<MeshManifest> {
        let content = std::fs::read_to_string(input).map_err(|e| TranspileError::io(input, e))?;
        let project_name = input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("k8s_mesh");
        let mesh = self.kubernetes_to_mesh(&content, project_name)?;
        write_json(output, &mesh)?;
        Ok(mesh)
    }

    /// Reads `mesh.json`, exports it to Docker Compose YAML, and writes `output`.
    pub fn export_mesh_file_to_compose(&self, input: &Path, output: &Path) -> Result<ComposeFile> {
        let mesh = read_mesh_json(input)?;
        let compose = self.mesh_to_compose(&mesh)?;
        let yaml = serde_yaml_ng::to_string(&compose)?;
        write_text(output, &yaml)?;
        Ok(compose)
    }

    /// Reads `mesh.json`, exports it to multi-document Kubernetes YAML, and writes `output`.
    pub fn export_mesh_file_to_k8s(
        &self,
        input: &Path,
        output: &Path,
    ) -> Result<Vec<serde_yaml_ng::Value>> {
        let mesh = read_mesh_json(input)?;
        let docs = self.mesh_to_kubernetes(&mesh)?;
        let yaml = self.mesh_to_kubernetes_yaml(&mesh)?;
        write_text(output, &yaml)?;
        Ok(docs)
    }
}

fn read_mesh_json(path: &Path) -> Result<MeshManifest> {
    let content = std::fs::read_to_string(path).map_err(|e| TranspileError::io(path, e))?;
    Ok(serde_json::from_str(&content)?)
}

fn write_json(path: &Path, mesh: &MeshManifest) -> Result<()> {
    let json = serde_json::to_string_pretty(mesh)?;
    write_text(path, &json)
}

fn write_text(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| TranspileError::io(parent, e))?;
        }
    }
    std::fs::write(path, content).map_err(|e| TranspileError::io(path, e))
}
