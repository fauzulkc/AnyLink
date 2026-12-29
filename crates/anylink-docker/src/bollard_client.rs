//! Production `DockerBackend` implementation powered by `bollard` over native
//! Unix sockets (Linux/macOS) or named pipes (Windows).

use crate::backend::{
    BoxFuture, ContainerCreateSpec, ContainerInspectInfo, DockerBackend, DockerInfo, ExecOutput,
    ExecRequest, LogsOptions, MountInfo, NetworkCreateSpec, NetworkInfo, VolumeInfo,
};
use crate::cgroups::{loopback_ssh_port_mapping, parse_port_binding, resolve_cgroups};
use crate::error::{DockerError, Result};
use crate::events::{ContainerEventFilter, EventStream, parse_bollard_event};
use bollard::Docker;
use bollard::body_full;
use bollard::container::LogOutput;
use bollard::exec::StartExecResults;
use bollard::models::{
    ContainerCreateBody, ContainerInspectResponse, EndpointSettings, ExecConfig, HostConfig, Ipam,
    IpamConfig, NetworkCreateRequest, NetworkingConfig, PortBinding, RestartPolicy,
    RestartPolicyNameEnum, VolumeCreateRequest,
};
use bollard::query_parameters::{
    CreateContainerOptions, CreateImageOptions, EventsOptions, InspectImageOptions,
    ListContainersOptions, LogsOptions as BollardLogsOptions, RemoveContainerOptions,
    RemoveVolumeOptions, StopContainerOptions, UploadToContainerOptions,
};
use futures_util::StreamExt;
use std::collections::HashMap;

/// Native Docker Engine API client backed by `bollard`.
#[derive(Clone)]
pub struct BollardClient {
    docker: Docker,
}

impl BollardClient {
    /// Connects to the local Docker daemon using platform defaults
    /// (`DOCKER_HOST`, Unix socket `/var/run/docker.sock`, or Windows named pipe).
    pub fn connect_default() -> Result<Self> {
        let docker = Docker::connect_with_local_defaults()?;
        Ok(Self { docker })
    }

    /// Wraps an already-configured `bollard::Docker` client.
    pub fn new(docker: Docker) -> Self {
        Self { docker }
    }

    /// Returns a reference to the inner `bollard::Docker` handle.
    pub fn inner(&self) -> &Docker {
        &self.docker
    }
}

fn parse_restart_policy(policy: Option<&str>) -> Option<RestartPolicy> {
    let raw = policy?.trim().to_ascii_lowercase();
    let name = match raw.as_str() {
        "" | "no" => RestartPolicyNameEnum::NO,
        "always" => RestartPolicyNameEnum::ALWAYS,
        "unless-stopped" => RestartPolicyNameEnum::UNLESS_STOPPED,
        "on-failure" => RestartPolicyNameEnum::ON_FAILURE,
        _ => return None,
    };
    Some(RestartPolicy {
        name: Some(name),
        maximum_retry_count: None,
    })
}

fn convert_inspect(resp: ContainerInspectResponse) -> ContainerInspectInfo {
    let id = resp.id.unwrap_or_default();
    let name = resp
        .name
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_string();
    let image = resp
        .config
        .as_ref()
        .and_then(|c| c.image.clone())
        .unwrap_or_default();

    let (running, status, exit_code, oom_killed, started_at) = match resp.state {
        Some(st) => (
            st.running.unwrap_or(false),
            st.status
                .map(|s| s.to_string().to_ascii_lowercase())
                .unwrap_or_else(|| "unknown".to_string()),
            st.exit_code.unwrap_or(0),
            st.oom_killed.unwrap_or(false),
            st.started_at,
        ),
        None => (false, "unknown".to_string(), 0, false, None),
    };

    let mut network_ips = HashMap::new();
    let mut ip_address = String::new();
    let mut ports = HashMap::new();
    if let Some(ns) = resp.network_settings {
        if let Some(nets) = ns.networks {
            for (k, v) in nets {
                if let Some(ip) = v.ip_address
                    && !ip.is_empty()
                {
                    if ip_address.is_empty() {
                        ip_address = ip.clone();
                    }
                    network_ips.insert(k, ip);
                }
            }
        }
        if let Some(ps) = ns.ports {
            for (k, bindings) in ps {
                let vals = bindings
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|b| {
                        let hp = b.host_port?;
                        let hi = b.host_ip.unwrap_or_default();
                        if hi.is_empty() {
                            Some(hp)
                        } else {
                            Some(format!("{hi}:{hp}"))
                        }
                    })
                    .collect();
                ports.insert(k, vals);
            }
        }
    }

    let (nano_cpus, memory, memory_swap, pids_limit) = match resp.host_config {
        Some(hc) => (hc.nano_cpus, hc.memory, hc.memory_swap, hc.pids_limit),
        None => (None, None, None, None),
    };

    let mounts = resp
        .mounts
        .unwrap_or_default()
        .into_iter()
        .map(|m| MountInfo {
            source: m.source.unwrap_or_default(),
            destination: m.destination.unwrap_or_default(),
            rw: m.rw.unwrap_or(false),
        })
        .collect();

    ContainerInspectInfo {
        id,
        name,
        image,
        running,
        status,
        exit_code,
        oom_killed,
        ip_address,
        network_ips,
        started_at,
        nano_cpus,
        memory,
        memory_swap,
        pids_limit,
        mounts,
        ports,
    }
}

impl DockerBackend for BollardClient {
    fn create_container(&self, spec: ContainerCreateSpec) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let resolved = resolve_cgroups(&spec.cgroups)?;

            let mut exposed_ports: Vec<String> = Vec::new();
            let mut port_bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();

            let mut mappings = Vec::with_capacity(spec.ports.len() + 1);
            if let Some(ssh_port) = spec.ssh_port {
                mappings.push(loopback_ssh_port_mapping(ssh_port)?);
            }
            for raw in &spec.ports {
                mappings.push(parse_port_binding(raw)?);
            }

            for pm in mappings {
                let key = pm.container_key();
                if !exposed_ports.contains(&key) {
                    exposed_ports.push(key.clone());
                }
                if let Some(hp) = pm.host_port {
                    port_bindings
                        .entry(key)
                        .or_insert_with(|| Some(Vec::new()))
                        .get_or_insert_with(Vec::new)
                        .push(PortBinding {
                            host_ip: pm.host_ip,
                            host_port: Some(hp.to_string()),
                        });
                }
            }

            let host_config = HostConfig {
                nano_cpus: resolved.nano_cpus,
                memory: resolved.memory_bytes,
                memory_swap: resolved.memory_swap_bytes,
                pids_limit: resolved.pids_limit,
                binds: if resolved.binds.is_empty() {
                    None
                } else {
                    Some(resolved.binds)
                },
                storage_opt: if resolved.storage_opt.is_empty() {
                    None
                } else {
                    Some(resolved.storage_opt)
                },
                port_bindings: if port_bindings.is_empty() {
                    None
                } else {
                    Some(port_bindings)
                },
                restart_policy: parse_restart_policy(spec.restart_policy.as_deref()),
                network_mode: spec.network.clone(),
                ..Default::default()
            };

            let networking_config = spec.network.as_ref().map(|net_name| {
                let mut endpoints = HashMap::new();
                endpoints.insert(
                    net_name.clone(),
                    EndpointSettings {
                        aliases: if spec.network_aliases.is_empty() {
                            None
                        } else {
                            Some(spec.network_aliases.clone())
                        },
                        ..Default::default()
                    },
                );
                NetworkingConfig {
                    endpoints_config: Some(endpoints),
                }
            });

            let config = ContainerCreateBody {
                image: Some(spec.image),
                cmd: if spec.command.is_empty() {
                    None
                } else {
                    Some(spec.command)
                },
                entrypoint: spec.entrypoint,
                working_dir: spec.workdir,
                env: if spec.env.is_empty() {
                    None
                } else {
                    Some(spec.env)
                },
                exposed_ports: if exposed_ports.is_empty() {
                    None
                } else {
                    Some(exposed_ports)
                },
                labels: if spec.labels.is_empty() {
                    None
                } else {
                    Some(spec.labels)
                },
                host_config: Some(host_config),
                networking_config,
                ..Default::default()
            };

            let opts = CreateContainerOptions {
                name: Some(spec.name),
                platform: String::new(),
            };

            let resp = self.docker.create_container(Some(opts), config).await?;
            Ok(resp.id)
        })
    }

    fn start_container<'a>(&'a self, id_or_name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.docker.start_container(id_or_name, None).await?;
            Ok(())
        })
    }

    fn stop_container<'a>(
        &'a self,
        id_or_name: &'a str,
        timeout_secs: i64,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.docker
                .stop_container(
                    id_or_name,
                    Some(StopContainerOptions {
                        t: i32::try_from(timeout_secs).ok(),
                        ..Default::default()
                    }),
                )
                .await?;
            Ok(())
        })
    }

    fn remove_container<'a>(
        &'a self,
        id_or_name: &'a str,
        force: bool,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.docker
                .remove_container(
                    id_or_name,
                    Some(RemoveContainerOptions {
                        force,
                        v: false,
                        link: false,
                    }),
                )
                .await?;
            Ok(())
        })
    }

    fn inspect_container<'a>(
        &'a self,
        id_or_name: &'a str,
    ) -> BoxFuture<'a, Result<ContainerInspectInfo>> {
        Box::pin(async move {
            let resp = self.docker.inspect_container(id_or_name, None).await?;
            Ok(convert_inspect(resp))
        })
    }

    fn list_containers<'a>(
        &'a self,
        all: bool,
        name_prefix: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<ContainerInspectInfo>>> {
        Box::pin(async move {
            let mut filters = HashMap::new();
            if let Some(prefix) = name_prefix {
                filters.insert("name".to_string(), vec![prefix.to_string()]);
            }
            let list = self
                .docker
                .list_containers(Some(ListContainersOptions {
                    all,
                    filters: if filters.is_empty() {
                        None
                    } else {
                        Some(filters)
                    },
                    ..Default::default()
                }))
                .await?;

            let mut out = Vec::with_capacity(list.len());
            for item in list {
                if let Some(id) = item.id
                    && let Ok(info) = self.inspect_container(&id).await
                {
                    out.push(info);
                }
            }
            Ok(out)
        })
    }

    fn exec(&self, req: ExecRequest) -> BoxFuture<'_, Result<ExecOutput>> {
        Box::pin(async move {
            if req.cmd.is_empty() {
                return Err(DockerError::Validation(
                    "Exec command must not be empty.".to_string(),
                ));
            }
            let created = self
                .docker
                .create_exec(
                    &req.target,
                    ExecConfig {
                        attach_stdout: Some(!req.detached),
                        attach_stderr: Some(!req.detached),
                        cmd: Some(req.cmd),
                        user: req.user,
                        working_dir: req.workdir,
                        env: if req.env.is_empty() {
                            None
                        } else {
                            Some(req.env)
                        },
                        ..Default::default()
                    },
                )
                .await?;

            if req.detached {
                let _ = self
                    .docker
                    .start_exec(
                        &created.id,
                        Some(bollard::exec::StartExecOptions {
                            detach: true,
                            ..Default::default()
                        }),
                    )
                    .await?;
                return Ok(ExecOutput {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }

            let mut stdout_buf = Vec::new();
            let mut stderr_buf = Vec::new();
            if let StartExecResults::Attached { mut output, .. } =
                self.docker.start_exec(&created.id, None).await?
            {
                while let Some(chunk) = output.next().await {
                    match chunk? {
                        LogOutput::StdOut { message } => stdout_buf.extend_from_slice(&message),
                        LogOutput::StdErr { message } => stderr_buf.extend_from_slice(&message),
                        LogOutput::Console { message } => stdout_buf.extend_from_slice(&message),
                        LogOutput::StdIn { .. } => {}
                    }
                }
            }

            let inspected = self.docker.inspect_exec(&created.id).await?;
            let exit_code = inspected.exit_code.unwrap_or(0);

            Ok(ExecOutput {
                exit_code,
                stdout: String::from_utf8_lossy(&stdout_buf).into_owned(),
                stderr: String::from_utf8_lossy(&stderr_buf).into_owned(),
            })
        })
    }

    fn upload_tar<'a>(
        &'a self,
        id_or_name: &'a str,
        dest_path: &'a str,
        tar_bytes: Vec<u8>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.docker
                .upload_to_container(
                    id_or_name,
                    Some(UploadToContainerOptions {
                        path: dest_path.to_string(),
                        ..Default::default()
                    }),
                    body_full(tar_bytes.into()),
                )
                .await?;
            Ok(())
        })
    }

    fn logs<'a>(&'a self, id_or_name: &'a str, opts: LogsOptions) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let tail = opts
                .tail
                .map(|n| n.to_string())
                .unwrap_or_else(|| "all".to_string());
            let mut stream = self.docker.logs(
                id_or_name,
                Some(BollardLogsOptions {
                    stdout: opts.stdout,
                    stderr: opts.stderr,
                    tail,
                    ..Default::default()
                }),
            );
            let mut out = Vec::new();
            while let Some(chunk) = stream.next().await {
                match chunk? {
                    LogOutput::StdOut { message }
                    | LogOutput::StdErr { message }
                    | LogOutput::Console { message } => out.extend_from_slice(&message),
                    LogOutput::StdIn { .. } => {}
                }
            }
            Ok(String::from_utf8_lossy(&out).into_owned())
        })
    }

    fn events(&self, filter: ContainerEventFilter) -> BoxFuture<'_, Result<EventStream>> {
        Box::pin(async move {
            let mut filters: HashMap<String, Vec<String>> = HashMap::new();
            filters.insert("type".to_string(), vec!["container".to_string()]);
            filters.insert("event".to_string(), filter.action_strings());
            if !filter.containers.is_empty() {
                filters.insert("container".to_string(), filter.containers.clone());
            }

            let raw_stream = self.docker.events(Some(EventsOptions {
                filters: Some(filters),
                ..Default::default()
            }));

            let mapped = raw_stream.filter_map(move |item| {
                let filter = filter.clone();
                async move {
                    match item {
                        Ok(msg) => {
                            let ev = parse_bollard_event(msg)?;
                            if filter.matches(&ev) {
                                Some(Ok(ev))
                            } else {
                                None
                            }
                        }
                        Err(e) => Some(Err(DockerError::from(e))),
                    }
                }
            });

            Ok(Box::pin(mapped) as EventStream)
        })
    }

    fn volume_create<'a>(
        &'a self,
        name: &'a str,
        driver: &'a str,
    ) -> BoxFuture<'a, Result<VolumeInfo>> {
        Box::pin(async move {
            let vol = self
                .docker
                .create_volume(VolumeCreateRequest {
                    name: Some(name.to_string()),
                    driver: Some(driver.to_string()),
                    ..Default::default()
                })
                .await?;
            Ok(VolumeInfo {
                name: vol.name,
                driver: vol.driver,
                mountpoint: vol.mountpoint,
            })
        })
    }

    fn volume_inspect<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<VolumeInfo>> {
        Box::pin(async move {
            let vol = self.docker.inspect_volume(name).await?;
            Ok(VolumeInfo {
                name: vol.name,
                driver: vol.driver,
                mountpoint: vol.mountpoint,
            })
        })
    }

    fn volume_rm<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.docker
                .remove_volume(name, None::<RemoveVolumeOptions>)
                .await?;
            Ok(())
        })
    }

    fn network_create(&self, spec: NetworkCreateSpec) -> BoxFuture<'_, Result<NetworkInfo>> {
        Box::pin(async move {
            let ipam = spec.subnet.as_ref().map(|subnet| Ipam {
                driver: Some("default".to_string()),
                config: Some(vec![IpamConfig {
                    subnet: Some(subnet.clone()),
                    ..Default::default()
                }]),
                ..Default::default()
            });

            let resp = self
                .docker
                .create_network(NetworkCreateRequest {
                    name: spec.name.clone(),
                    driver: Some(spec.driver.clone()),
                    ipam,
                    labels: if spec.labels.is_empty() {
                        None
                    } else {
                        Some(spec.labels)
                    },
                    ..Default::default()
                })
                .await?;

            Ok(NetworkInfo {
                id: resp.id,
                name: spec.name,
                driver: spec.driver,
                subnets: spec.subnet.into_iter().collect(),
            })
        })
    }

    fn network_inspect<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<NetworkInfo>> {
        Box::pin(async move {
            let resp = self.docker.inspect_network(name, None).await?;
            let subnets = resp
                .ipam
                .and_then(|i| i.config)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|c| c.subnet)
                .collect();
            Ok(NetworkInfo {
                id: resp.id.unwrap_or_default(),
                name: resp.name.unwrap_or_else(|| name.to_string()),
                driver: resp.driver.unwrap_or_default(),
                subnets,
            })
        })
    }

    fn network_rm<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.docker.remove_network(name).await?;
            Ok(())
        })
    }

    fn pull_image<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut stream = self.docker.create_image(
                Some(CreateImageOptions {
                    from_image: Some(image.to_string()),
                    ..Default::default()
                }),
                None,
                None,
            );
            while let Some(chunk) = stream.next().await {
                let _ = chunk?;
            }
            Ok(())
        })
    }

    fn image_exists<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            match self
                .docker
                .inspect_image(image, None::<InspectImageOptions>)
                .await
            {
                Ok(_) => Ok(true),
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => Ok(false),
                Err(e) => Err(DockerError::from(e)),
            }
        })
    }

    fn info(&self) -> BoxFuture<'_, Result<DockerInfo>> {
        Box::pin(async move {
            let info = self.docker.info().await?;
            Ok(DockerInfo {
                server_version: info.server_version.unwrap_or_default(),
                operating_system: info.operating_system.unwrap_or_default(),
                architecture: info.architecture.unwrap_or_default(),
                os_type: info.os_type.unwrap_or_default(),
                containers_running: info.containers_running.unwrap_or(0),
            })
        })
    }
}
