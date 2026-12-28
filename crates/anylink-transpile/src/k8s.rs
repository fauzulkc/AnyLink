//! Multi-document Kubernetes YAML (`Deployment`, `Pod`, `Service`, `ConfigMap`, `Secret`)
//! <-> AnyLink `mesh.json` transpiler.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value as JsonValue;
use serde_yaml_ng::{Mapping, Value as YamlValue};

use crate::TranspilerOptions;
use crate::error::{Result, TranspileError};
use crate::model::{
    MeshManifest, MeshNetwork, MeshService, MeshVolume, json_to_yaml, yaml_to_json,
};
use crate::units::{format_cpu, memory_to_k8s_mi, parse_k8s_cpu, parse_k8s_memory};

const PASSTHROUGH_K8S_META: &str = "k8s_metadata";
const PASSTHROUGH_K8S_REPLICAS: &str = "k8s_replicas";
const PASSTHROUGH_K8S_POD_VOLUMES: &str = "k8s_pod_volumes";
const PASSTHROUGH_K8S_CONTAINER_EXTRA: &str = "k8s_container_extra";
const PASSTHROUGH_K8S_RESOURCES: &str = "k8s_resources";
const PASSTHROUGH_K8S_UNRESOLVED_ENV: &str = "k8s_unresolved_env";

#[derive(Debug, Default)]
struct K8sServicePorts {
    selector: BTreeMap<String, String>,
    ports: Vec<String>,
}

/// Parses a multi-document Kubernetes YAML string and transpiles it to a [`MeshManifest`].
pub fn kubernetes_to_mesh(
    k8s_yaml: &str,
    project_name: &str,
    options: &TranspilerOptions,
) -> Result<MeshManifest> {
    let mut docs = Vec::new();
    for doc in serde_yaml_ng::Deserializer::from_str(k8s_yaml) {
        let val = YamlValue::deserialize(doc)?;
        if !val.is_null() {
            docs.push(val);
        }
    }
    kubernetes_docs_to_mesh(&docs, project_name, options)
}

/// Transpiles a slice of parsed Kubernetes YAML documents into a [`MeshManifest`].
///
/// Phase 1 collects `ConfigMap`, `Secret` (`stringData` + base64-decoded `data`), and
/// `Service` port mappings (including selectors).
/// Phase 2 extracts `Deployment` and `Pod` containers, resolving `envFrom`,
/// `configMapKeyRef`, `secretKeyRef`, `resources.limits`, and `volumeMounts`.
pub fn kubernetes_docs_to_mesh(
    docs: &[YamlValue],
    project_name: &str,
    options: &TranspilerOptions,
) -> Result<MeshManifest> {
    let mut configmaps: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut secrets: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut service_ports_by_name: BTreeMap<String, K8sServicePorts> = BTreeMap::new();

    // Phase 1: Index ConfigMaps, Secrets, and Services.
    for doc in docs {
        let Some(map) = doc.as_mapping() else {
            continue;
        };
        let kind = get_str(map, "kind").unwrap_or_default();
        let meta = map
            .get(YamlValue::String("metadata".into()))
            .and_then(YamlValue::as_mapping);
        let name = meta.and_then(|m| get_str(m, "name")).unwrap_or_default();
        if name.is_empty() {
            continue;
        }

        match kind {
            "ConfigMap" => {
                let mut entries = BTreeMap::new();
                if let Some(data) = map
                    .get(YamlValue::String("data".into()))
                    .and_then(YamlValue::as_mapping)
                {
                    for (k, v) in data {
                        if let Some(key) = k.as_str() {
                            entries.insert(key.to_string(), yaml_value_to_string(v));
                        }
                    }
                }
                configmaps.insert(name.to_string(), entries);
            }
            "Secret" => {
                let mut entries = BTreeMap::new();
                if let Some(data) = map
                    .get(YamlValue::String("data".into()))
                    .and_then(YamlValue::as_mapping)
                {
                    for (k, v) in data {
                        if let Some(key) = k.as_str() {
                            let raw_b64 = yaml_value_to_string(v);
                            let decoded = decode_base64(&raw_b64).map_err(|reason| {
                                TranspileError::InvalidBase64 {
                                    secret: name.to_string(),
                                    key: key.to_string(),
                                    reason,
                                }
                            })?;
                            entries.insert(key.to_string(), decoded);
                        }
                    }
                }
                if let Some(sdata) = map
                    .get(YamlValue::String("stringData".into()))
                    .and_then(YamlValue::as_mapping)
                {
                    for (k, v) in sdata {
                        if let Some(key) = k.as_str() {
                            entries.insert(key.to_string(), yaml_value_to_string(v));
                        }
                    }
                }
                secrets.insert(name.to_string(), entries);
            }
            "Service" => {
                let Some(spec) = map
                    .get(YamlValue::String("spec".into()))
                    .and_then(YamlValue::as_mapping)
                else {
                    continue;
                };
                let selector = extract_string_map(spec.get(YamlValue::String("selector".into())));
                let mut ports = Vec::new();
                if let Some(raw_ports) = spec
                    .get(YamlValue::String("ports".into()))
                    .and_then(YamlValue::as_sequence)
                {
                    for p in raw_ports {
                        let Some(pmap) = p.as_mapping() else {
                            continue;
                        };
                        if let Some(port_num) = pmap
                            .get(YamlValue::String("port".into()))
                            .and_then(YamlValue::as_u64)
                        {
                            let target = pmap
                                .get(YamlValue::String("targetPort".into()))
                                .map(yaml_value_to_string)
                                .unwrap_or_else(|| port_num.to_string());
                            let proto = get_str(pmap, "protocol")
                                .filter(|pr| !pr.eq_ignore_ascii_case("TCP"))
                                .map(|pr| format!("/{}", pr.to_ascii_lowercase()))
                                .unwrap_or_default();
                            ports.push(format!("{port_num}:{target}{proto}"));
                        }
                    }
                }
                if !ports.is_empty() {
                    service_ports_by_name
                        .insert(name.to_string(), K8sServicePorts { selector, ports });
                }
            }
            _ => {}
        }
    }

    // Phase 2: Extract Deployments and Pods.
    let mut mesh_services = BTreeMap::new();
    let mut active_volumes: BTreeSet<String> = BTreeSet::new();

    for doc in docs {
        let Some(map) = doc.as_mapping() else {
            continue;
        };
        let kind = get_str(map, "kind").unwrap_or_default();
        if kind != "Deployment" && kind != "Pod" {
            continue;
        }
        let meta = map
            .get(YamlValue::String("metadata".into()))
            .and_then(YamlValue::as_mapping);
        let workload_name = meta.and_then(|m| get_str(m, "name")).unwrap_or("workload");

        let (pod_meta, pod_spec, replicas) = if kind == "Deployment" {
            let spec = map
                .get(YamlValue::String("spec".into()))
                .and_then(YamlValue::as_mapping);
            let replicas = spec
                .and_then(|s| s.get(YamlValue::String("replicas".into())))
                .and_then(YamlValue::as_u64);
            let tpl = spec
                .and_then(|s| s.get(YamlValue::String("template".into())))
                .and_then(YamlValue::as_mapping);
            let pm = tpl
                .and_then(|t| t.get(YamlValue::String("metadata".into())))
                .and_then(YamlValue::as_mapping);
            let ps = tpl
                .and_then(|t| t.get(YamlValue::String("spec".into())))
                .and_then(YamlValue::as_mapping);
            (pm, ps, replicas)
        } else {
            let ps = map
                .get(YamlValue::String("spec".into()))
                .and_then(YamlValue::as_mapping);
            (meta, ps, None)
        };

        let Some(pod_spec) = pod_spec else {
            continue;
        };

        let pod_labels = pod_meta
            .map(|m| extract_string_map(m.get(YamlValue::String("labels".into()))))
            .unwrap_or_default();

        // Index pod spec.volumes for lossless export.
        let mut pod_volumes_json = serde_json::Map::new();
        if let Some(pvols) = pod_spec
            .get(YamlValue::String("volumes".into()))
            .and_then(YamlValue::as_sequence)
        {
            for pv in pvols {
                if let Some(vname) = pv.get("name").and_then(YamlValue::as_str) {
                    pod_volumes_json.insert(vname.to_string(), yaml_to_json(pv));
                }
            }
        }

        let Some(containers) = pod_spec
            .get(YamlValue::String("containers".into()))
            .and_then(YamlValue::as_sequence)
        else {
            continue;
        };

        for container in containers {
            let Some(cmap) = container.as_mapping() else {
                continue;
            };
            let c_name = get_str(cmap, "name").unwrap_or(workload_name).to_string();
            let image = get_str(cmap, "image")
                .map(str::to_string)
                .unwrap_or_else(|| options.default_base_image.clone());

            let mut command = match cmap.get(YamlValue::String("command".into())) {
                Some(YamlValue::Sequence(seq)) => seq.iter().map(yaml_value_to_string).collect(),
                Some(YamlValue::String(s)) => vec![s.clone()],
                _ => vec![
                    "tail".to_string(),
                    "-f".to_string(),
                    "/dev/null".to_string(),
                ],
            };
            if let Some(YamlValue::Sequence(args)) = cmap.get(YamlValue::String("args".into())) {
                if cmap.contains_key(YamlValue::String("command".into())) {
                    for a in args {
                        command.push(yaml_value_to_string(a));
                    }
                } else {
                    command = args.iter().map(yaml_value_to_string).collect();
                }
            }

            let workdir = get_str(cmap, "workingDir")
                .unwrap_or("/workspace")
                .to_string();

            // Resolve envFrom + env (with configMapKeyRef / secretKeyRef).
            let mut env_map = BTreeMap::new();
            let mut unresolved_env = Vec::new();

            if let Some(env_from) = cmap
                .get(YamlValue::String("envFrom".into()))
                .and_then(YamlValue::as_sequence)
            {
                for item in env_from {
                    let Some(imap) = item.as_mapping() else {
                        continue;
                    };
                    let prefix = get_str(imap, "prefix").unwrap_or_default();
                    if let Some(cm_ref) = imap
                        .get(YamlValue::String("configMapRef".into()))
                        .and_then(YamlValue::as_mapping)
                    {
                        if let Some(cm_name) = get_str(cm_ref, "name") {
                            if let Some(data) = configmaps.get(cm_name) {
                                for (k, v) in data {
                                    env_map.insert(format!("{prefix}{k}"), v.clone());
                                }
                            } else {
                                unresolved_env.push(yaml_to_json(item));
                            }
                        }
                    } else if let Some(sec_ref) = imap
                        .get(YamlValue::String("secretRef".into()))
                        .and_then(YamlValue::as_mapping)
                    {
                        if let Some(sec_name) = get_str(sec_ref, "name") {
                            if let Some(data) = secrets.get(sec_name) {
                                for (k, v) in data {
                                    env_map.insert(format!("{prefix}{k}"), v.clone());
                                }
                            } else {
                                unresolved_env.push(yaml_to_json(item));
                            }
                        }
                    }
                }
            }

            if let Some(env_list) = cmap
                .get(YamlValue::String("env".into()))
                .and_then(YamlValue::as_sequence)
            {
                for item in env_list {
                    let Some(emap) = item.as_mapping() else {
                        continue;
                    };
                    let Some(var_name) = get_str(emap, "name") else {
                        continue;
                    };
                    if let Some(val) = emap.get(YamlValue::String("value".into())) {
                        env_map.insert(var_name.to_string(), yaml_value_to_string(val));
                    } else if let Some(vf) = emap
                        .get(YamlValue::String("valueFrom".into()))
                        .and_then(YamlValue::as_mapping)
                    {
                        if let Some(cm_key) = vf
                            .get(YamlValue::String("configMapKeyRef".into()))
                            .and_then(YamlValue::as_mapping)
                        {
                            let cm_name = get_str(cm_key, "name").unwrap_or_default();
                            let key = get_str(cm_key, "key").unwrap_or_default();
                            if let Some(v) = configmaps.get(cm_name).and_then(|m| m.get(key)) {
                                env_map.insert(var_name.to_string(), v.clone());
                            } else {
                                unresolved_env.push(yaml_to_json(item));
                            }
                        } else if let Some(sec_key) = vf
                            .get(YamlValue::String("secretKeyRef".into()))
                            .and_then(YamlValue::as_mapping)
                        {
                            let sec_name = get_str(sec_key, "name").unwrap_or_default();
                            let key = get_str(sec_key, "key").unwrap_or_default();
                            if let Some(v) = secrets.get(sec_name).and_then(|m| m.get(key)) {
                                env_map.insert(var_name.to_string(), v.clone());
                            } else {
                                unresolved_env.push(yaml_to_json(item));
                            }
                        } else {
                            unresolved_env.push(yaml_to_json(item));
                        }
                    }
                }
            }

            // Resources (limits preferred, fallback to requests, else defaults).
            let resources = cmap
                .get(YamlValue::String("resources".into()))
                .and_then(YamlValue::as_mapping);
            let limits = resources
                .and_then(|r| r.get(YamlValue::String("limits".into())))
                .and_then(YamlValue::as_mapping);
            let requests = resources
                .and_then(|r| r.get(YamlValue::String("requests".into())))
                .and_then(YamlValue::as_mapping);

            let raw_cpu = limits
                .and_then(|l| l.get(YamlValue::String("cpu".into())))
                .or_else(|| requests.and_then(|r| r.get(YamlValue::String("cpu".into()))));
            let cpus = raw_cpu
                .and_then(|v| match v {
                    YamlValue::Number(n) => n.as_f64(),
                    YamlValue::String(s) => parse_k8s_cpu(s).ok(),
                    _ => None,
                })
                .unwrap_or(1.0);

            let raw_mem = limits
                .and_then(|l| l.get(YamlValue::String("memory".into())))
                .or_else(|| requests.and_then(|r| r.get(YamlValue::String("memory".into()))));
            let memory = raw_mem
                .map(|v| parse_k8s_memory(&yaml_value_to_string(v)))
                .unwrap_or_else(|| "512m".to_string());

            // Volume mounts.
            let mut service_volumes = Vec::new();
            if let Some(vms) = cmap
                .get(YamlValue::String("volumeMounts".into()))
                .and_then(YamlValue::as_sequence)
            {
                for vm in vms {
                    let Some(vmap) = vm.as_mapping() else {
                        continue;
                    };
                    let vname = get_str(vmap, "name").unwrap_or("vol");
                    let mpath = get_str(vmap, "mountPath").unwrap_or("/shared");
                    let mode = if vmap
                        .get(YamlValue::String("readOnly".into()))
                        .and_then(YamlValue::as_bool)
                        .unwrap_or(false)
                    {
                        "ro"
                    } else {
                        "rw"
                    };
                    active_volumes.insert(vname.to_string());
                    service_volumes.push(format!("{vname}:{mpath}:{mode}"));
                }
            }

            // Ports: match Service by container name, workload name, or selector labels.
            let mut ports = service_ports_by_name
                .get(&c_name)
                .or_else(|| service_ports_by_name.get(workload_name))
                .or_else(|| {
                    service_ports_by_name.values().find(|sp| {
                        !sp.selector.is_empty()
                            && sp
                                .selector
                                .iter()
                                .all(|(k, v)| pod_labels.get(k) == Some(v))
                    })
                })
                .map(|sp| sp.ports.clone())
                .unwrap_or_default();

            if ports.is_empty() {
                if let Some(cports) = cmap
                    .get(YamlValue::String("ports".into()))
                    .and_then(YamlValue::as_sequence)
                {
                    for cp in cports {
                        if let Some(num) = cp.get("containerPort").and_then(YamlValue::as_u64) {
                            let proto = cp
                                .get("protocol")
                                .and_then(YamlValue::as_str)
                                .filter(|pr| !pr.eq_ignore_ascii_case("TCP"))
                                .map(|pr| format!("/{}", pr.to_ascii_lowercase()))
                                .unwrap_or_default();
                            ports.push(format!("{num}:{num}{proto}"));
                        }
                    }
                }
            }

            // Passthrough metadata for lossless K8s round-trip.
            let mut passthrough = BTreeMap::new();
            if let Some(m) = meta {
                passthrough.insert(
                    PASSTHROUGH_K8S_META.to_string(),
                    yaml_to_json(&YamlValue::Mapping(m.clone())),
                );
            }
            if let Some(r) = replicas {
                passthrough.insert(
                    PASSTHROUGH_K8S_REPLICAS.to_string(),
                    JsonValue::Number(r.into()),
                );
            }
            if !pod_volumes_json.is_empty() {
                passthrough.insert(
                    PASSTHROUGH_K8S_POD_VOLUMES.to_string(),
                    JsonValue::Object(pod_volumes_json.clone()),
                );
            }
            if let Some(r) = resources {
                passthrough.insert(
                    PASSTHROUGH_K8S_RESOURCES.to_string(),
                    yaml_to_json(&YamlValue::Mapping(r.clone())),
                );
            }
            if !unresolved_env.is_empty() {
                passthrough.insert(
                    PASSTHROUGH_K8S_UNRESOLVED_ENV.to_string(),
                    JsonValue::Array(unresolved_env),
                );
            }
            let known_c_keys = [
                "name",
                "image",
                "command",
                "args",
                "workingDir",
                "env",
                "envFrom",
                "resources",
                "volumeMounts",
                "ports",
            ];
            let mut extra_c = serde_json::Map::new();
            for (k, v) in cmap {
                if let Some(ks) = k.as_str() {
                    if !known_c_keys.contains(&ks) {
                        extra_c.insert(ks.to_string(), yaml_to_json(v));
                    }
                }
            }
            if !extra_c.is_empty() {
                passthrough.insert(
                    PASSTHROUGH_K8S_CONTAINER_EXTRA.to_string(),
                    JsonValue::Object(extra_c),
                );
            }

            mesh_services.insert(
                c_name.clone(),
                MeshService {
                    container_name: Some(format!("mesh-{c_name}")),
                    image: Some(image),
                    command,
                    environment: env_map,
                    volumes: service_volumes,
                    ports,
                    cpus,
                    memory,
                    memory_swap: None,
                    pids_limit: 128,
                    workdir,
                    src: None,
                    build: None,
                    depends_on: BTreeMap::new(),
                    healthcheck: None,
                    restart: None,
                    networks: Vec::new(),
                    env_file: Vec::new(),
                    host_links: Vec::new(),
                    _passthrough: passthrough,
                },
            );
        }
    }

    let shared_volumes = active_volumes.into_iter().map(MeshVolume::new).collect();

    Ok(MeshManifest {
        schema: Some("http://json-schema.org/draft-07/schema#".to_string()),
        name: Some(project_name.to_string()),
        description: Some(format!(
            "Transpiled AnyLink ext4 development mesh from Kubernetes YAML ({project_name})"
        )),
        version: Some("1.0.0".to_string()),
        // Omit colliding hardcoded subnet (172.30.0.0/16) so Docker IPAM allocates cleanly.
        network: MeshNetwork {
            name: Some(format!("{project_name}_net")),
            driver: "bridge".to_string(),
            subnet: None,
            _passthrough: BTreeMap::new(),
        },
        networks: BTreeMap::new(),
        shared_volumes,
        volumes: BTreeMap::new(),
        services: mesh_services,
        _passthrough: BTreeMap::new(),
    })
}

/// Exports a [`MeshManifest`] into a list of clean Kubernetes YAML documents
/// (`Deployment` + `Service` per exposed service).
pub fn mesh_to_kubernetes(
    mesh: &MeshManifest,
    options: &TranspilerOptions,
) -> Result<Vec<YamlValue>> {
    let mut docs = Vec::new();

    for (svc_name, svc) in &mesh.services {
        let replicas = svc
            ._passthrough
            .get(PASSTHROUGH_K8S_REPLICAS)
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);

        let mut labels = Mapping::new();
        labels.insert(
            YamlValue::String("app".into()),
            YamlValue::String(svc_name.clone()),
        );

        let mut container = Mapping::new();
        container.insert(
            YamlValue::String("name".into()),
            YamlValue::String(svc_name.clone()),
        );
        container.insert(
            YamlValue::String("image".into()),
            YamlValue::String(
                svc.image
                    .clone()
                    .unwrap_or_else(|| options.default_base_image.clone()),
            ),
        );
        container.insert(
            YamlValue::String("command".into()),
            YamlValue::Sequence(
                svc.command
                    .iter()
                    .map(|s| YamlValue::String(s.clone()))
                    .collect(),
            ),
        );

        if svc.workdir != "/workspace" {
            container.insert(
                YamlValue::String("workingDir".into()),
                YamlValue::String(svc.workdir.clone()),
            );
        }

        // Resources.limits (preserving requests if originally captured).
        let mut limits = Mapping::new();
        limits.insert(
            YamlValue::String("cpu".into()),
            YamlValue::String(format_cpu(svc.cpus)),
        );
        limits.insert(
            YamlValue::String("memory".into()),
            YamlValue::String(memory_to_k8s_mi(&svc.memory)),
        );
        let mut resources = Mapping::new();
        resources.insert(
            YamlValue::String("limits".into()),
            YamlValue::Mapping(limits),
        );
        if let Some(JsonValue::Object(orig_res)) = svc._passthrough.get(PASSTHROUGH_K8S_RESOURCES) {
            if let Some(reqs) = orig_res.get("requests") {
                resources.insert(YamlValue::String("requests".into()), json_to_yaml(reqs));
            }
        }
        container.insert(
            YamlValue::String("resources".into()),
            YamlValue::Mapping(resources),
        );

        // Env
        if !svc.environment.is_empty() {
            let env_seq: Vec<YamlValue> = svc
                .environment
                .iter()
                .map(|(k, v)| {
                    let mut m = Mapping::new();
                    m.insert(
                        YamlValue::String("name".into()),
                        YamlValue::String(k.clone()),
                    );
                    m.insert(
                        YamlValue::String("value".into()),
                        YamlValue::String(v.clone()),
                    );
                    YamlValue::Mapping(m)
                })
                .collect();
            container.insert(
                YamlValue::String("env".into()),
                YamlValue::Sequence(env_seq),
            );
        }

        // Restore extra container fields (probes, securityContext, etc.).
        if let Some(JsonValue::Object(extra_c)) =
            svc._passthrough.get(PASSTHROUGH_K8S_CONTAINER_EXTRA)
        {
            for (k, v) in extra_c {
                container.insert(YamlValue::String(k.clone()), json_to_yaml(v));
            }
        }

        // Volumes & volumeMounts
        let orig_pod_vols = svc
            ._passthrough
            .get(PASSTHROUGH_K8S_POD_VOLUMES)
            .and_then(JsonValue::as_object);

        let mut volume_mounts = Vec::new();
        let mut pod_volumes = Vec::new();
        let mut seen_vols = BTreeSet::new();

        for v in &svc.volumes {
            let parts: Vec<&str> = v.split(':').collect();
            if parts.len() >= 2 {
                let vname = parts[0];
                let mpath = parts[1];
                let read_only = parts.get(2).is_some_and(|m| *m == "ro");
                let mut vm = Mapping::new();
                vm.insert(
                    YamlValue::String("name".into()),
                    YamlValue::String(vname.to_string()),
                );
                vm.insert(
                    YamlValue::String("mountPath".into()),
                    YamlValue::String(mpath.to_string()),
                );
                if read_only {
                    vm.insert(YamlValue::String("readOnly".into()), YamlValue::Bool(true));
                }
                volume_mounts.push(YamlValue::Mapping(vm));

                if seen_vols.insert(vname.to_string()) {
                    if let Some(orig) = orig_pod_vols.and_then(|m| m.get(vname)) {
                        pod_volumes.push(json_to_yaml(orig));
                    } else {
                        let mut pv = Mapping::new();
                        pv.insert(
                            YamlValue::String("name".into()),
                            YamlValue::String(vname.to_string()),
                        );
                        pv.insert(
                            YamlValue::String("emptyDir".into()),
                            YamlValue::Mapping(Mapping::new()),
                        );
                        pod_volumes.push(YamlValue::Mapping(pv));
                    }
                }
            }
        }

        if !volume_mounts.is_empty() {
            container.insert(
                YamlValue::String("volumeMounts".into()),
                YamlValue::Sequence(volume_mounts),
            );
        }

        let mut pod_spec = Mapping::new();
        pod_spec.insert(
            YamlValue::String("containers".into()),
            YamlValue::Sequence(vec![YamlValue::Mapping(container)]),
        );
        if !pod_volumes.is_empty() {
            pod_spec.insert(
                YamlValue::String("volumes".into()),
                YamlValue::Sequence(pod_volumes),
            );
        }

        let mut tpl_meta = Mapping::new();
        tpl_meta.insert(
            YamlValue::String("labels".into()),
            YamlValue::Mapping(labels.clone()),
        );

        let mut template = Mapping::new();
        template.insert(
            YamlValue::String("metadata".into()),
            YamlValue::Mapping(tpl_meta),
        );
        template.insert(
            YamlValue::String("spec".into()),
            YamlValue::Mapping(pod_spec),
        );

        let mut selector = Mapping::new();
        selector.insert(
            YamlValue::String("matchLabels".into()),
            YamlValue::Mapping(labels.clone()),
        );

        let mut dep_spec = Mapping::new();
        dep_spec.insert(
            YamlValue::String("replicas".into()),
            YamlValue::Number(replicas.into()),
        );
        dep_spec.insert(
            YamlValue::String("selector".into()),
            YamlValue::Mapping(selector),
        );
        dep_spec.insert(
            YamlValue::String("template".into()),
            YamlValue::Mapping(template),
        );

        let mut dep_meta = Mapping::new();
        dep_meta.insert(
            YamlValue::String("name".into()),
            YamlValue::String(svc_name.clone()),
        );
        dep_meta.insert(
            YamlValue::String("labels".into()),
            YamlValue::Mapping(labels.clone()),
        );

        let mut dep = Mapping::new();
        dep.insert(
            YamlValue::String("apiVersion".into()),
            YamlValue::String("apps/v1".into()),
        );
        dep.insert(
            YamlValue::String("kind".into()),
            YamlValue::String("Deployment".into()),
        );
        dep.insert(
            YamlValue::String("metadata".into()),
            YamlValue::Mapping(dep_meta),
        );
        dep.insert(
            YamlValue::String("spec".into()),
            YamlValue::Mapping(dep_spec),
        );
        docs.push(YamlValue::Mapping(dep));

        // 2. Service (if ports exposed)
        let svc_ports = parse_mesh_ports_for_k8s(&svc.ports);
        if !svc_ports.is_empty() {
            let mut s_meta = Mapping::new();
            s_meta.insert(
                YamlValue::String("name".into()),
                YamlValue::String(svc_name.clone()),
            );
            s_meta.insert(
                YamlValue::String("labels".into()),
                YamlValue::Mapping(labels.clone()),
            );

            let mut s_spec = Mapping::new();
            s_spec.insert(
                YamlValue::String("selector".into()),
                YamlValue::Mapping(labels),
            );
            s_spec.insert(
                YamlValue::String("ports".into()),
                YamlValue::Sequence(svc_ports),
            );

            let mut k8s_svc = Mapping::new();
            k8s_svc.insert(
                YamlValue::String("apiVersion".into()),
                YamlValue::String("v1".into()),
            );
            k8s_svc.insert(
                YamlValue::String("kind".into()),
                YamlValue::String("Service".into()),
            );
            k8s_svc.insert(
                YamlValue::String("metadata".into()),
                YamlValue::Mapping(s_meta),
            );
            k8s_svc.insert(YamlValue::String("spec".into()), YamlValue::Mapping(s_spec));
            docs.push(YamlValue::Mapping(k8s_svc));
        }
    }

    Ok(docs)
}

/// Exports a [`MeshManifest`] as a multi-document Kubernetes YAML string separated by `---`.
pub fn mesh_to_kubernetes_yaml(mesh: &MeshManifest, options: &TranspilerOptions) -> Result<String> {
    let docs = mesh_to_kubernetes(mesh, options)?;
    let mut rendered = Vec::with_capacity(docs.len());
    for doc in &docs {
        rendered.push(serde_yaml_ng::to_string(doc)?);
    }
    Ok(rendered.join("---\n"))
}

fn parse_mesh_ports_for_k8s(ports: &[String]) -> Vec<YamlValue> {
    let mut out = Vec::new();
    for raw in ports {
        let (port_spec, protocol) = match raw.rsplit_once('/') {
            Some((left, proto)) => (left, Some(proto.to_ascii_uppercase())),
            None => (raw.as_str(), None),
        };
        let parts: Vec<&str> = port_spec.split(':').collect();
        let (host_port, target_port) = match parts.as_slice() {
            [single] => (single.parse::<u64>().ok(), single.parse::<u64>().ok()),
            [host, target] => (host.parse::<u64>().ok(), target.parse::<u64>().ok()),
            [_ip, host, target] => (host.parse::<u64>().ok(), target.parse::<u64>().ok()),
            _ => (None, None),
        };
        if let (Some(p_host), Some(p_target)) = (host_port, target_port) {
            let mut m = Mapping::new();
            m.insert(
                YamlValue::String("name".into()),
                YamlValue::String(format!("port-{p_host}")),
            );
            m.insert(
                YamlValue::String("port".into()),
                YamlValue::Number(p_host.into()),
            );
            m.insert(
                YamlValue::String("targetPort".into()),
                YamlValue::Number(p_target.into()),
            );
            if let Some(proto) = protocol.filter(|p| p != "TCP") {
                m.insert(
                    YamlValue::String("protocol".into()),
                    YamlValue::String(proto),
                );
            }
            out.push(YamlValue::Mapping(m));
        }
    }
    out
}

fn get_str<'a>(map: &'a Mapping, key: &str) -> Option<&'a str> {
    map.get(YamlValue::String(key.to_string()))
        .and_then(YamlValue::as_str)
}

fn extract_string_map(value: Option<&YamlValue>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(YamlValue::Mapping(map)) = value {
        for (k, v) in map {
            if let Some(ks) = k.as_str() {
                out.insert(ks.to_string(), yaml_value_to_string(v));
            }
        }
    }
    out
}

fn yaml_value_to_string(v: &YamlValue) -> String {
    match v {
        YamlValue::String(s) => s.clone(),
        YamlValue::Bool(b) => b.to_string(),
        YamlValue::Number(n) => n.to_string(),
        YamlValue::Null => String::new(),
        other => serde_yaml_ng::to_string(other)
            .unwrap_or_default()
            .trim()
            .to_string(),
    }
}

/// Minimal RFC 4648 standard base64 decoder for Kubernetes Secret `data` entries.
/// Ignores ASCII whitespace (newlines/spaces common in multi-line YAML secrets).
pub(crate) fn decode_base64(input: &str) -> std::result::Result<String, String> {
    let filtered: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if filtered.is_empty() {
        return Ok(String::new());
    }
    if filtered.len() % 4 != 0 {
        return Err("length must be a multiple of 4".to_string());
    }

    let mut out = Vec::with_capacity((filtered.len() / 4) * 3);
    for chunk in filtered.chunks_exact(4) {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (idx, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                if idx < 2 {
                    return Err("invalid padding position".to_string());
                }
                pad += 1;
                vals[idx] = 0;
            } else {
                if pad > 0 {
                    return Err("non-trailing padding".to_string());
                }
                vals[idx] = match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return Err(format!("invalid character '{}'", b as char)),
                };
            }
        }
        let n = ((vals[0] as u32) << 18)
            | ((vals[1] as u32) << 12)
            | ((vals[2] as u32) << 6)
            | (vals[3] as u32);
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if pad < 1 {
            out.push((n & 0xff) as u8);
        }
    }

    String::from_utf8(out).map_err(|e| format!("decoded bytes are not valid UTF-8: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decoder_works() {
        assert_eq!(decode_base64("").unwrap(), "");
        assert_eq!(decode_base64("c2VjcmV0").unwrap(), "secret");
        assert_eq!(decode_base64("c3Vw\nZXI=\n").unwrap(), "super");
        assert_eq!(decode_base64("YQ==").unwrap(), "a");
        assert!(decode_base64("abc").is_err());
        assert!(decode_base64("!!!!").is_err());
    }
}
