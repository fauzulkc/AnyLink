//! Kubernetes and Docker CPU / memory unit normalization.

use crate::error::{Result, TranspileError};

const KIB: f64 = 1024.0;
const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;

/// Converts a Kubernetes/Docker CPU string (`"500m"`, `"250m"`, `"1.5"`, `"2"`, `"100000n"`)
/// into floating-point cores.
pub fn parse_k8s_cpu(cpu_str: &str) -> Result<f64> {
    let s = cpu_str.trim();
    if s.is_empty() {
        return Err(TranspileError::InvalidUnit {
            value: cpu_str.to_string(),
            reason: "empty CPU value".to_string(),
        });
    }

    let cores = if let Some(num) = s.strip_suffix('m') {
        let v = parse_finite_non_negative(num, cpu_str)?;
        v / 1000.0
    } else if let Some(num) = s.strip_suffix('u') {
        let v = parse_finite_non_negative(num, cpu_str)?;
        v / 1_000_000.0
    } else if let Some(num) = s.strip_suffix('n') {
        let v = parse_finite_non_negative(num, cpu_str)?;
        v / 1_000_000_000.0
    } else {
        parse_finite_non_negative(s, cpu_str)?
    };

    Ok(cores)
}

fn parse_finite_non_negative(raw: &str, original: &str) -> Result<f64> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| TranspileError::InvalidUnit {
            value: original.to_string(),
            reason: "expected numeric CPU quantity".to_string(),
        })?;
    if !v.is_finite() || v < 0.0 {
        return Err(TranspileError::InvalidUnit {
            value: original.to_string(),
            reason: "CPU value must be finite and non-negative".to_string(),
        });
    }
    Ok(v)
}

/// Formats floating-point CPU cores matching Python's `str(float)` convention
/// (`0.5` -> `"0.5"`, `1.0` -> `"1.0"`, `0.75` -> `"0.75"`).
pub fn format_cpu(cpus: f64) -> String {
    if cpus.fract() == 0.0 {
        format!("{cpus:.1}")
    } else {
        format!("{cpus}")
    }
}

/// Converts a Kubernetes or Docker memory string (e.g. `"256Mi"`, `"1Gi"`, `"512M"`,
/// `"2048Ki"`, `"512m"`, `"1.5Gi"`) into a Docker-compatible megabyte string (`"256m"`, `"1024m"`).
///
/// Matches the contract of `scripts/manifest_transpiler.py::parse_k8s_memory`.
/// If the input cannot be parsed as a known quantity, returns the trimmed string unchanged.
pub fn parse_k8s_memory(mem_str: &str) -> String {
    parse_k8s_memory_strict(mem_str).unwrap_or_else(|_| mem_str.trim().to_string())
}

/// Strict variant of [`parse_k8s_memory`] that returns an error on unrecognized formats.
pub fn parse_k8s_memory_strict(mem_str: &str) -> Result<String> {
    let s = mem_str.trim();
    if s.is_empty() {
        return Err(TranspileError::InvalidUnit {
            value: mem_str.to_string(),
            reason: "empty memory value".to_string(),
        });
    }

    let split_idx = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num_part, unit_part) = s.split_at(split_idx);
    if num_part.is_empty() {
        return Err(TranspileError::InvalidUnit {
            value: mem_str.to_string(),
            reason: "missing numeric magnitude".to_string(),
        });
    }

    let val: f64 = num_part.parse().map_err(|_| TranspileError::InvalidUnit {
        value: mem_str.to_string(),
        reason: "invalid numeric magnitude".to_string(),
    })?;
    if !val.is_finite() || val < 0.0 {
        return Err(TranspileError::InvalidUnit {
            value: mem_str.to_string(),
            reason: "memory value must be finite and non-negative".to_string(),
        });
    }

    let unit_lower = unit_part.trim().to_ascii_lowercase();
    let mb: u64 = match unit_lower.as_str() {
        "ti" | "t" | "tb" | "tib" => (val * 1024.0 * 1024.0).round() as u64,
        "gi" | "g" | "gb" | "gib" => (val * 1024.0).round() as u64,
        "mi" | "m" | "mb" | "mib" => val.round() as u64,
        "ki" | "k" | "kb" | "kib" => ((val as u64) / 1024).max(1),
        "b" | "" => {
            if val >= MIB {
                (val / MIB).round().max(1.0) as u64
            } else if val > 0.0 && unit_lower == "b" {
                1
            } else {
                // Match legacy Python contract where bare integers like "512" become "512m"
                val.round() as u64
            }
        }
        other => {
            return Err(TranspileError::InvalidUnit {
                value: mem_str.to_string(),
                reason: format!("unrecognized memory unit '{other}'"),
            });
        }
    };

    Ok(format!("{mb}m"))
}

/// Parses a Kubernetes or Docker memory string into exact bytes.
pub fn parse_k8s_memory_bytes(mem_str: &str) -> Result<u64> {
    let s = mem_str.trim();
    let split_idx = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num_part, unit_part) = s.split_at(split_idx);
    if num_part.is_empty() {
        return Err(TranspileError::InvalidUnit {
            value: mem_str.to_string(),
            reason: "missing numeric magnitude".to_string(),
        });
    }
    let val: f64 = num_part.parse().map_err(|_| TranspileError::InvalidUnit {
        value: mem_str.to_string(),
        reason: "invalid numeric magnitude".to_string(),
    })?;
    if !val.is_finite() || val < 0.0 {
        return Err(TranspileError::InvalidUnit {
            value: mem_str.to_string(),
            reason: "memory value must be finite and non-negative".to_string(),
        });
    }

    let bytes = match unit_part.trim() {
        "Ti" | "ti" | "TiB" => val * TIB,
        "Gi" | "gi" | "GiB" => val * GIB,
        "Mi" | "mi" | "MiB" => val * MIB,
        "Ki" | "ki" | "KiB" => val * KIB,
        "T" | "t" | "TB" | "tb" => val * 1_000_000_000_000.0,
        "G" | "g" | "GB" | "gb" => val * 1_000_000_000.0,
        "M" | "m" | "MB" | "mb" => val * 1_000_000.0,
        "K" | "k" | "KB" | "kb" => val * 1_000.0,
        "B" | "b" | "" => val,
        other => {
            return Err(TranspileError::InvalidUnit {
                value: mem_str.to_string(),
                reason: format!("unrecognized memory unit '{other}'"),
            });
        }
    };
    Ok(bytes.round() as u64)
}

/// Converts a Docker-style memory string (e.g. `"256m"`, `"1g"`, `"1024m"`) to
/// Kubernetes binary mebibytes (`"256Mi"`, `"1024Mi"`).
pub fn memory_to_k8s_mi(mem_str: &str) -> String {
    let normalized = parse_k8s_memory(mem_str);
    if let Some(num) = normalized.strip_suffix('m') {
        format!("{num}Mi")
    } else if let Some(num) = normalized.strip_suffix('M') {
        format!("{num}Mi")
    } else {
        normalized
    }
}

/// Helper to extract a CPU float from a `serde_yaml_ng::Value` (number or string).
pub fn yaml_value_to_cpu(value: &serde_yaml_ng::Value) -> Option<f64> {
    match value {
        serde_yaml_ng::Value::Number(n) => n.as_f64().filter(|v| v.is_finite() && *v >= 0.0),
        serde_yaml_ng::Value::String(s) => parse_k8s_cpu(s).ok(),
        _ => None,
    }
}

/// Helper to extract a normalized memory string from a `serde_yaml_ng::Value`.
pub fn yaml_value_to_memory(value: &serde_yaml_ng::Value) -> Option<String> {
    match value {
        serde_yaml_ng::Value::String(s) => Some(parse_k8s_memory(s)),
        serde_yaml_ng::Value::Number(n) => Some(parse_k8s_memory(&n.to_string())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_parsing_matches_contract() {
        assert_eq!(parse_k8s_cpu("500m").unwrap(), 0.5);
        assert_eq!(parse_k8s_cpu("250m").unwrap(), 0.25);
        assert_eq!(parse_k8s_cpu("750m").unwrap(), 0.75);
        assert_eq!(parse_k8s_cpu("1.5").unwrap(), 1.5);
        assert_eq!(parse_k8s_cpu("2").unwrap(), 2.0);
        assert!((parse_k8s_cpu("1000u").unwrap() - 0.001).abs() < 1e-12);
        assert!((parse_k8s_cpu("500000n").unwrap() - 0.0005).abs() < 1e-12);
        assert!(parse_k8s_cpu("").is_err());
        assert!(parse_k8s_cpu("-1").is_err());
        assert!(parse_k8s_cpu("abc").is_err());
    }

    #[test]
    fn memory_parsing_matches_contract() {
        assert_eq!(parse_k8s_memory("256Mi"), "256m");
        assert_eq!(parse_k8s_memory("1Gi"), "1024m");
        assert_eq!(parse_k8s_memory("512M"), "512m");
        assert_eq!(parse_k8s_memory("512m"), "512m");
        assert_eq!(parse_k8s_memory("2048Ki"), "2m");
        assert_eq!(parse_k8s_memory("512Ki"), "1m");
        assert_eq!(parse_k8s_memory("1.5Gi"), "1536m");
        assert_eq!(parse_k8s_memory("1Ti"), "1048576m");
        assert_eq!(parse_k8s_memory("512MB"), "512m");
        assert_eq!(parse_k8s_memory("2gb"), "2048m");
        assert_eq!(parse_k8s_memory("536870912"), "512m");
        assert_eq!(parse_k8s_memory_bytes("1Gi").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_k8s_memory_bytes("256Mi").unwrap(), 256 * 1024 * 1024);
        assert_eq!(parse_k8s_memory_bytes("512M").unwrap(), 512_000_000);
        assert_eq!(memory_to_k8s_mi("256m"), "256Mi");
        assert_eq!(memory_to_k8s_mi("1Gi"), "1024Mi");
    }

    #[test]
    fn cpu_formatting_matches_contract() {
        assert_eq!(format_cpu(0.5), "0.5");
        assert_eq!(format_cpu(0.75), "0.75");
        assert_eq!(format_cpu(1.0), "1.0");
        assert_eq!(format_cpu(2.0), "2.0");
        assert_eq!(format_cpu(1.5), "1.5");
    }
}
