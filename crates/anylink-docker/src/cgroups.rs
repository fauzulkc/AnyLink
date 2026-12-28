//! Strict validation and conversion of container cgroup limits, volumes, storage options,
//! and loopback-enforced SSH port bindings.

use crate::error::{DockerError, Result};
use anylink_core::guard::{LOOPBACK_ADDR, format_loopback_port_binding};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const NANO_CPUS_PER_CORE: f64 = 1_000_000_000.0;
const BYTES_KIB: i64 = 1024;
const BYTES_MIB: i64 = 1024 * 1024;
const BYTES_GIB: i64 = 1024 * 1024 * 1024;

/// Raw resource limit specification matching CLI flags and `mesh.json` fields.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CgroupLimits {
    pub cpus: Option<f64>,
    pub memory: Option<String>,
    pub memory_swap: Option<String>,
    pub pids_limit: Option<i64>,
    #[serde(default)]
    pub volumes: Vec<String>,
    #[serde(default)]
    pub storage_opt: Vec<String>,
}

/// Validated, Docker Engine API-ready cgroup and storage configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedCgroups {
    pub nano_cpus: Option<i64>,
    pub memory_bytes: Option<i64>,
    pub memory_swap_bytes: Option<i64>,
    pub pids_limit: Option<i64>,
    pub binds: Vec<String>,
    pub storage_opt: HashMap<String, String>,
}

/// Parsed Docker port mapping (`host_ip:host_port:container_port/proto`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortMapping {
    pub host_ip: Option<String>,
    pub host_port: Option<u16>,
    pub container_port: u16,
    pub protocol: String,
}

impl PortMapping {
    /// Returns the Docker exposed port key, e.g. `"22/tcp"`.
    pub fn container_key(&self) -> String {
        format!("{}/{}", self.container_port, self.protocol)
    }

    /// Formats the canonical CLI/spec port binding string.
    pub fn to_spec_string(&self) -> String {
        match (&self.host_ip, self.host_port) {
            (Some(ip), Some(hp)) => format!("{ip}:{hp}:{}/{}", self.container_port, self.protocol),
            (None, Some(hp)) => format!("{hp}:{}/{}", self.container_port, self.protocol),
            _ => format!("{}/{}", self.container_port, self.protocol),
        }
    }
}

/// Converts a positive `--cpus` value (e.g. `0.5`, `1.5`, `2.0`) to Docker `NanoCpus`.
pub fn parse_cpus(cpus: f64) -> Result<i64> {
    if !cpus.is_finite() || cpus <= 0.0 {
        return Err(DockerError::Validation(format!(
            "Invalid --cpus value '{cpus}'. Must be a finite positive number (e.g. 0.5, 1.5, 2.0)."
        )));
    }
    let nanos = (cpus * NANO_CPUS_PER_CORE).round();
    if !nanos.is_finite() || nanos < 1.0 || nanos > (i64::MAX as f64) {
        return Err(DockerError::Validation(format!(
            "Invalid --cpus value '{cpus}': out of valid NanoCpus range."
        )));
    }
    Ok(nanos as i64)
}

/// Parses a Docker `--memory` / `--memory-swap` size string (`<num>[b|k|m|g]`) into bytes.
/// Matches `scripts/sandbox_manager.py`: rejects zero, negative, empty, or unknown suffixes.
pub fn parse_memory_bytes(raw: &str) -> Result<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DockerError::Validation(
            "Invalid --memory value ''. Format must be <num>[b|k|m|g] (e.g. 512m, 2g).".to_string(),
        ));
    }

    let bytes = trimmed.as_bytes();
    let last = bytes[bytes.len() - 1];
    let (digits, multiplier) = match last.to_ascii_lowercase() {
        b'b' => (&trimmed[..trimmed.len() - 1], 1i64),
        b'k' => (&trimmed[..trimmed.len() - 1], BYTES_KIB),
        b'm' => (&trimmed[..trimmed.len() - 1], BYTES_MIB),
        b'g' => (&trimmed[..trimmed.len() - 1], BYTES_GIB),
        _ => {
            return Err(DockerError::Validation(format!(
                "Invalid --memory value '{raw}'. Format must be <num>[b|k|m|g] (e.g. 512m, 2g)."
            )));
        }
    };

    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(DockerError::Validation(format!(
            "Invalid --memory value '{raw}'. Format must be <num>[b|k|m|g] (e.g. 512m, 2g)."
        )));
    }

    let count: i64 = digits.parse().map_err(|_| {
        DockerError::Validation(format!("Invalid --memory value '{raw}': integer overflow."))
    })?;

    count.checked_mul(multiplier).ok_or_else(|| {
        DockerError::Validation(format!(
            "Invalid --memory value '{raw}': byte size overflow."
        ))
    })
}

/// Validates `--pids-limit`: must be strictly positive.
pub fn parse_pids_limit(pids: i64) -> Result<i64> {
    if pids <= 0 {
        return Err(DockerError::Validation(format!(
            "Invalid --pids-limit value '{pids}'. Must be a positive integer."
        )));
    }
    Ok(pids)
}

/// Validates a `-v` volume mount spec (`<source>:<dest>[:<mode>]`).
/// Handles Windows drive letters (e.g. `C:\path:/container/path[:rw]`).
pub fn validate_volume_spec(spec: &str) -> Result<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(DockerError::Validation(
            "Volume mount spec must not be empty.".to_string(),
        ));
    }

    let (source, rest) = split_volume_source(trimmed)?;
    if source.is_empty() {
        return Err(DockerError::Validation(format!(
            "Invalid volume spec '{spec}': empty source."
        )));
    }

    let mut parts = rest.split(':');
    let dest = parts.next().unwrap_or("").trim();
    if dest.is_empty() || !dest.starts_with('/') {
        return Err(DockerError::Validation(format!(
            "Invalid volume spec '{spec}': container destination must be an absolute path starting with '/'."
        )));
    }

    if let Some(mode) = parts.next() {
        let m = mode.trim();
        if m.is_empty() {
            return Err(DockerError::Validation(format!(
                "Invalid volume spec '{spec}': empty mount mode."
            )));
        }
        // Check mode tokens (e.g. rw, ro, z, Z, cached, delegated, consistent, nocopy)
        for token in m.split(',') {
            match token {
                "rw" | "ro" | "z" | "Z" | "cached" | "delegated" | "consistent" | "nocopy"
                | "rprivate" | "private" | "rshared" | "shared" | "rslave" | "slave" => {}
                other => {
                    return Err(DockerError::Validation(format!(
                        "Invalid volume spec '{spec}': unsupported mount option '{other}'."
                    )));
                }
            }
        }
    }

    if parts.next().is_some() {
        return Err(DockerError::Validation(format!(
            "Invalid volume spec '{spec}': too many ':' segments."
        )));
    }

    Ok(trimmed.to_string())
}

fn split_volume_source(spec: &str) -> Result<(&str, &str)> {
    let bytes = spec.as_bytes();
    // Handle Windows drive letter prefix like `C:\foo:/bar` or `C:/foo:/bar`
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let sep = spec[2..].find(':').ok_or_else(|| {
            DockerError::Validation(format!(
                "Invalid volume spec '{spec}': expected <source>:<dest>[:<mode>]."
            ))
        })?;
        let idx = 2 + sep;
        return Ok((spec[..idx].trim(), spec[idx + 1..].trim()));
    }

    let idx = spec.find(':').ok_or_else(|| {
        DockerError::Validation(format!(
            "Invalid volume spec '{spec}': expected <source>:<dest>[:<mode>]."
        ))
    })?;
    Ok((spec[..idx].trim(), spec[idx + 1..].trim()))
}

/// Validates and parses a `--storage-opt` entry (`key=value`).
pub fn parse_storage_opt(spec: &str) -> Result<(String, String)> {
    let trimmed = spec.trim();
    let (key, val) = trimmed.split_once('=').ok_or_else(|| {
        DockerError::Validation(format!(
            "Invalid --storage-opt '{spec}'. Expected 'key=value' (e.g. 'size=10G')."
        ))
    })?;
    let k = key.trim();
    let v = val.trim();
    if k.is_empty() || v.is_empty() {
        return Err(DockerError::Validation(format!(
            "Invalid --storage-opt '{spec}'. Both key and value must be non-empty."
        )));
    }
    Ok((k.to_string(), v.to_string()))
}

/// Validates and resolves all fields of `CgroupLimits` into Docker HostConfig values.
///
/// When `memory` is set and `memory_swap` is omitted, `memory_swap_bytes` defaults
/// to `memory_bytes` (disabling swap spillover), matching `sandbox_manager.py` and
/// `mesh_orchestrator.py`.
pub fn resolve_cgroups(limits: &CgroupLimits) -> Result<ResolvedCgroups> {
    let nano_cpus = match limits.cpus {
        Some(c) => Some(parse_cpus(c)?),
        None => None,
    };

    let memory_bytes = match limits.memory.as_deref() {
        Some(m) if !m.trim().is_empty() => Some(parse_memory_bytes(m)?),
        _ => None,
    };

    let memory_swap_bytes = match limits.memory_swap.as_deref() {
        Some(ms) if !ms.trim().is_empty() => Some(parse_memory_bytes(ms)?),
        _ => memory_bytes,
    };

    if let (Some(mem), Some(swap)) = (memory_bytes, memory_swap_bytes) {
        if swap < mem {
            return Err(DockerError::Validation(format!(
                "Invalid --memory-swap: swap ({swap} bytes) must be >= memory ({mem} bytes)."
            )));
        }
    }

    let pids_limit = match limits.pids_limit {
        Some(p) => Some(parse_pids_limit(p)?),
        None => None,
    };

    let mut binds = Vec::with_capacity(limits.volumes.len());
    for v in &limits.volumes {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            binds.push(validate_volume_spec(trimmed)?);
        }
    }

    let mut storage_opt = HashMap::new();
    for sopt in &limits.storage_opt {
        let trimmed = sopt.trim();
        if !trimmed.is_empty() {
            let (k, v) = parse_storage_opt(trimmed)?;
            storage_opt.insert(k, v);
        }
    }

    Ok(ResolvedCgroups {
        nano_cpus,
        memory_bytes,
        memory_swap_bytes,
        pids_limit,
        binds,
        storage_opt,
    })
}

/// Builds a loopback-only SSH port mapping using `anylink_core::guard::format_loopback_port_binding`.
pub fn loopback_ssh_port_mapping(host_port: u16) -> Result<PortMapping> {
    let spec = format_loopback_port_binding(host_port)?;
    parse_port_binding(&spec)
}

/// Parses a Docker port binding string (`[host_ip:][host_port:]container_port[/proto]`).
///
/// Enforces the security rule that any binding targeting container SSH port `22`
/// MUST bind exclusively to `127.0.0.1`.
pub fn parse_port_binding(spec: &str) -> Result<PortMapping> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(DockerError::Validation(
            "Port binding must not be empty.".to_string(),
        ));
    }

    let (addr_part, protocol) = match trimmed.split_once('/') {
        Some((a, p)) => {
            let proto = p.trim().to_ascii_lowercase();
            if proto != "tcp" && proto != "udp" && proto != "sctp" {
                return Err(DockerError::Validation(format!(
                    "Invalid port protocol '{p}' in '{spec}'."
                )));
            }
            (a.trim(), proto)
        }
        None => (trimmed, "tcp".to_string()),
    };

    let parts: Vec<&str> = addr_part.split(':').collect();
    let (host_ip, host_port, container_port) = match parts.as_slice() {
        [c] => (None, None, parse_port_num(c, spec)?),
        [h, c] => (
            None,
            Some(parse_port_num(h, spec)?),
            parse_port_num(c, spec)?,
        ),
        [ip, h, c] => {
            let ip_s = ip.trim();
            if ip_s.is_empty() {
                return Err(DockerError::Validation(format!(
                    "Empty host IP in port binding '{spec}'."
                )));
            }
            (
                Some(ip_s.to_string()),
                Some(parse_port_num(h, spec)?),
                parse_port_num(c, spec)?,
            )
        }
        _ => {
            return Err(DockerError::Validation(format!(
                "Invalid port binding syntax '{spec}'."
            )));
        }
    };

    if container_port == 22 && host_port.is_some() {
        match host_ip.as_deref() {
            Some(LOOPBACK_ADDR) => {}
            other => {
                return Err(DockerError::Security(format!(
                    "Container SSH port 22 must be bound strictly to {LOOPBACK_ADDR}, got {:?} in '{spec}'.",
                    other.unwrap_or("0.0.0.0")
                )));
            }
        }
    }

    Ok(PortMapping {
        host_ip,
        host_port,
        container_port,
        protocol,
    })
}

fn parse_port_num(raw: &str, full_spec: &str) -> Result<u16> {
    let p: u16 = raw.trim().parse().map_err(|_| {
        DockerError::Validation(format!("Invalid port number '{raw}' in '{full_spec}'."))
    })?;
    if p == 0 {
        return Err(DockerError::Validation(format!(
            "Port must be non-zero in '{full_spec}'."
        )));
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpus_conversion_and_validation() {
        assert_eq!(parse_cpus(0.5).unwrap(), 500_000_000);
        assert_eq!(parse_cpus(1.5).unwrap(), 1_500_000_000);
        assert_eq!(parse_cpus(2.0).unwrap(), 2_000_000_000);
        assert!(parse_cpus(0.0).is_err());
        assert!(parse_cpus(-2.0).is_err());
        assert!(parse_cpus(f64::NAN).is_err());
        assert!(parse_cpus(f64::INFINITY).is_err());
    }

    #[test]
    fn memory_conversion_and_validation() {
        assert_eq!(parse_memory_bytes("128b").unwrap(), 128);
        assert_eq!(parse_memory_bytes("64k").unwrap(), 64 * 1024);
        assert_eq!(parse_memory_bytes("256m").unwrap(), 268_435_456);
        assert_eq!(parse_memory_bytes("128M").unwrap(), 134_217_728);
        assert_eq!(parse_memory_bytes("2G").unwrap(), 2 * 1024 * 1024 * 1024);

        for bad in ["", "0m", "-128m", "256", "256mb", "invalid_mem", "12.5m"] {
            assert!(parse_memory_bytes(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn pids_volumes_storage_opt_validation() {
        assert_eq!(parse_pids_limit(64).unwrap(), 64);
        assert!(parse_pids_limit(0).is_err());
        assert!(parse_pids_limit(-5).is_err());

        assert!(validate_volume_spec("mesh_contracts:/shared/contracts").is_ok());
        assert!(validate_volume_spec("my_vol:/workspace:ro").is_ok());
        assert!(validate_volume_spec(r"C:\work\proj:/workspace:rw").is_ok());
        assert!(validate_volume_spec("no_colon").is_err());
        assert!(validate_volume_spec("vol:relative/path").is_err());
        assert!(validate_volume_spec("vol:/path:bogus").is_err());

        assert_eq!(
            parse_storage_opt("size=10G").unwrap(),
            ("size".to_string(), "10G".to_string())
        );
        assert!(parse_storage_opt("missing_eq").is_err());
        assert!(parse_storage_opt("=10G").is_err());
        assert!(parse_storage_opt("size=").is_err());
    }

    #[test]
    fn resolve_cgroups_defaults_memory_swap_to_memory() {
        let limits = CgroupLimits {
            cpus: Some(0.5),
            memory: Some("256m".to_string()),
            memory_swap: None,
            pids_limit: Some(64),
            volumes: vec!["mesh_contracts:/shared/contracts".to_string()],
            storage_opt: vec!["size=10G".to_string()],
        };
        let resolved = resolve_cgroups(&limits).unwrap();
        assert_eq!(resolved.nano_cpus, Some(500_000_000));
        assert_eq!(resolved.memory_bytes, Some(268_435_456));
        assert_eq!(resolved.memory_swap_bytes, Some(268_435_456));
        assert_eq!(resolved.pids_limit, Some(64));
        assert_eq!(resolved.binds, vec!["mesh_contracts:/shared/contracts"]);
        assert_eq!(
            resolved.storage_opt.get("size").map(String::as_str),
            Some("10G")
        );

        let bad_swap = CgroupLimits {
            memory: Some("256m".to_string()),
            memory_swap: Some("128m".to_string()),
            ..Default::default()
        };
        assert!(resolve_cgroups(&bad_swap).is_err());
    }

    #[test]
    fn ssh_port_binding_enforces_loopback() {
        let ok = loopback_ssh_port_mapping(2222).unwrap();
        assert_eq!(ok.host_ip.as_deref(), Some("127.0.0.1"));
        assert_eq!(ok.host_port, Some(2222));
        assert_eq!(ok.container_port, 22);

        assert!(loopback_ssh_port_mapping(0).is_err());
        assert!(parse_port_binding("0.0.0.0:2222:22").is_err());
        assert!(parse_port_binding("2222:22").is_err());
        assert!(parse_port_binding("127.0.0.1:2222:22").is_ok());
        assert!(parse_port_binding("127.0.0.1:8000:8000").is_ok());
        assert!(parse_port_binding("8000:8000").is_ok());
    }
}
