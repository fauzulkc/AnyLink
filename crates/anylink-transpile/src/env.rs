//! `.env` / `env_file` parser and Docker Compose variable interpolation.

use std::collections::BTreeMap;
use std::path::Path;

use crate::error::{Result, TranspileError};
use crate::model::EnvFileEntry;

/// Controls how unresolved variable references are handled during interpolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnresolvedMode {
    /// Replace unset variables (with no default operator) with `""` (Compose default).
    Empty,
    /// Preserve unset variable syntax verbatim (useful for lossless round-trips).
    Preserve,
    /// Return an error when an unset variable is referenced without a default operator.
    Error,
}

/// Parses the contents of a `.env` or Docker Compose `env_file` into an ordered map.
///
/// Supports:
/// - UTF-8 BOM stripping
/// - `#` full-line comments and inline comments for unquoted values
/// - Optional leading `export ` prefix
/// - Single-quoted literals (no escaping or interpolation)
/// - Double-quoted strings (`\n`, `\r`, `\t`, `\\`, `\"`, `\$`, multi-line, interpolation)
/// - Unquoted values with interpolation
pub fn parse_dotenv(content: &str) -> Result<BTreeMap<String, String>> {
    parse_dotenv_with_context(content, &BTreeMap::new())
}

/// Parses a `.env` string using `base_vars` as initial interpolation context.
pub fn parse_dotenv_with_context(
    content: &str,
    base_vars: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut result = BTreeMap::new();
    let mut context = base_vars.clone();

    let chars: Vec<char> = stripped.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        // Skip horizontal whitespace and blank lines.
        while i < len && matches!(chars[i], ' ' | '\t' | '\r' | '\n') {
            i += 1;
        }
        if i >= len {
            break;
        }
        // Comment line.
        if chars[i] == '#' {
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        // Parse KEY (with optional `export ` prefix).
        let line_start = i;
        while i < len && chars[i] != '=' && chars[i] != '\n' && chars[i] != '\r' {
            i += 1;
        }
        if i >= len || chars[i] != '=' {
            // Skip malformed line without '=' (matches lenient dotenv behavior).
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        let raw_key: String = chars[line_start..i].iter().collect();
        let key = raw_key
            .trim()
            .strip_prefix("export")
            .and_then(|rest| {
                if rest.starts_with([' ', '\t']) {
                    Some(rest.trim())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| raw_key.trim())
            .to_string();

        // Advance past '='.
        i += 1;
        while i < len && matches!(chars[i], ' ' | '\t') {
            i += 1;
        }

        if key.is_empty() {
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        let value = if i < len && chars[i] == '\'' {
            // Single-quoted literal: no escape processing, no interpolation.
            i += 1;
            let mut buf = String::new();
            while i < len && chars[i] != '\'' {
                buf.push(chars[i]);
                i += 1;
            }
            if i < len && chars[i] == '\'' {
                i += 1;
            }
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            buf
        } else if i < len && chars[i] == '"' {
            // Double-quoted: escape sequences + interpolation.
            i += 1;
            let mut buf = String::new();
            while i < len && chars[i] != '"' {
                if chars[i] == '\\' && i + 1 < len {
                    i += 1;
                    match chars[i] {
                        'n' => buf.push('\n'),
                        'r' => buf.push('\r'),
                        't' => buf.push('\t'),
                        '\\' => buf.push('\\'),
                        '"' => buf.push('"'),
                        '$' => {
                            // Keep escaped dollar literal as '$$' for interpolate()
                            buf.push('$');
                            buf.push('$');
                        }
                        other => {
                            buf.push('\\');
                            buf.push(other);
                        }
                    }
                } else {
                    buf.push(chars[i]);
                }
                i += 1;
            }
            if i < len && chars[i] == '"' {
                i += 1;
            }
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            interpolate_with_mode(&buf, &context, UnresolvedMode::Empty)?
        } else {
            // Unquoted: read until newline, stripping trailing inline comment preceded by whitespace.
            let mut buf = String::new();
            while i < len && chars[i] != '\n' && chars[i] != '\r' {
                if chars[i] == '#' && buf.ends_with([' ', '\t']) {
                    while i < len && chars[i] != '\n' && chars[i] != '\r' {
                        i += 1;
                    }
                    break;
                }
                buf.push(chars[i]);
                i += 1;
            }
            let trimmed = buf.trim_end().to_string();
            interpolate_with_mode(&trimmed, &context, UnresolvedMode::Empty)?
        };

        context.insert(key.clone(), value.clone());
        result.insert(key, value);
    }

    Ok(result)
}

/// Reads and parses a single `.env` file from disk.
pub fn parse_env_file(path: &Path) -> Result<BTreeMap<String, String>> {
    let content = std::fs::read_to_string(path).map_err(|e| TranspileError::io(path, e))?;
    parse_dotenv(&content)
}

/// Loads and merges a list of Compose `env_file` entries relative to `base_dir`.
///
/// Missing files are skipped when `entry.is_required()` is `false`.
pub fn load_env_files(
    base_dir: Option<&Path>,
    entries: &[EnvFileEntry],
    initial_context: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut merged = BTreeMap::new();
    let mut context = initial_context.clone();

    for entry in entries {
        let raw_path = entry.path();
        let resolved = match base_dir {
            Some(dir) if !Path::new(raw_path).is_absolute() => dir.join(raw_path),
            _ => Path::new(raw_path).to_path_buf(),
        };

        if !resolved.exists() {
            if entry.is_required() {
                return Err(TranspileError::MissingEnvFile(resolved));
            }
            continue;
        }

        let content =
            std::fs::read_to_string(&resolved).map_err(|e| TranspileError::io(&resolved, e))?;
        let parsed = parse_dotenv_with_context(&content, &context)?;
        for (k, v) in parsed {
            context.insert(k.clone(), v.clone());
            merged.insert(k, v);
        }
    }

    Ok(merged)
}

/// Interpolates Docker Compose variables using default Compose semantics (`UnresolvedMode::Empty`).
pub fn interpolate(input: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    interpolate_with_mode(input, vars, UnresolvedMode::Empty)
}

/// Interpolates Docker Compose variables in `input` against `vars`.
///
/// Supported syntax:
/// - `$$` -> literal `$`
/// - `$VAR`
/// - `${VAR}`
/// - `${VAR:-default}` (unset or empty -> `default`)
/// - `${VAR-default}` (unset -> `default`)
/// - `${VAR:?error}` (unset or empty -> error)
/// - `${VAR?error}` (unset -> error)
/// - `${VAR:+alt}` (set and non-empty -> `alt`, else empty)
/// - `${VAR+alt}` (set -> `alt`, else empty)
pub fn interpolate_with_mode(
    input: &str,
    vars: &BTreeMap<String, String>,
    mode: UnresolvedMode,
) -> Result<String> {
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < len {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }

        if i + 1 >= len {
            out.push('$');
            break;
        }

        match chars[i + 1] {
            '$' => {
                out.push('$');
                i += 2;
            }
            '{' => {
                let start = i;
                i += 2;
                let expr_start = i;
                let mut depth = 1usize;
                while i < len && depth > 0 {
                    if chars[i] == '$' && i + 1 < len && chars[i + 1] == '{' {
                        depth += 1;
                        i += 2;
                        continue;
                    }
                    if chars[i] == '}' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    i += 1;
                }

                if depth != 0 {
                    // Unclosed `${...`: emit verbatim.
                    let raw: String = chars[start..].iter().collect();
                    out.push_str(&raw);
                    break;
                }

                let expr: String = chars[expr_start..i].iter().collect();
                i += 1; // skip '}'
                let raw_expr = format!("${{{expr}}}");
                let resolved = eval_braced_expr(&expr, &raw_expr, vars, mode)?;
                out.push_str(&resolved);
            }
            c if is_var_start(c) => {
                let var_start = i + 1;
                let mut j = var_start + 1;
                while j < len && is_var_char(chars[j]) {
                    j += 1;
                }
                let name: String = chars[var_start..j].iter().collect();
                i = j;
                match vars.get(&name) {
                    Some(v) => out.push_str(v),
                    None => match mode {
                        UnresolvedMode::Empty => {}
                        UnresolvedMode::Preserve => {
                            out.push('$');
                            out.push_str(&name);
                        }
                        UnresolvedMode::Error => {
                            return Err(TranspileError::EnvInterpolation {
                                variable: name,
                                message: "variable is not set".to_string(),
                            });
                        }
                    },
                }
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }

    Ok(out)
}

fn eval_braced_expr(
    expr: &str,
    raw_expr: &str,
    vars: &BTreeMap<String, String>,
    mode: UnresolvedMode,
) -> Result<String> {
    // Split variable name from optional operator.
    let name_end = expr.find(|c: char| !is_var_char(c)).unwrap_or(expr.len());
    let name = &expr[..name_end];
    let rest = &expr[name_end..];

    if name.is_empty() || !name.starts_with(is_var_start) {
        return Ok(raw_expr.to_string());
    }

    if rest.is_empty() {
        return match vars.get(name) {
            Some(v) => Ok(v.clone()),
            None => match mode {
                UnresolvedMode::Empty => Ok(String::new()),
                UnresolvedMode::Preserve => Ok(raw_expr.to_string()),
                UnresolvedMode::Error => Err(TranspileError::EnvInterpolation {
                    variable: name.to_string(),
                    message: "variable is not set".to_string(),
                }),
            },
        };
    }

    let val = vars.get(name).map(String::as_str);
    let is_set = val.is_some();
    let is_non_empty = val.is_some_and(|v| !v.is_empty());

    if let Some(default) = rest.strip_prefix(":-") {
        if is_non_empty {
            Ok(val.unwrap_or_default().to_string())
        } else {
            interpolate_with_mode(default, vars, mode)
        }
    } else if let Some(default) = rest.strip_prefix('-') {
        if is_set {
            Ok(val.unwrap_or_default().to_string())
        } else {
            interpolate_with_mode(default, vars, mode)
        }
    } else if let Some(msg) = rest.strip_prefix(":?") {
        if is_non_empty {
            Ok(val.unwrap_or_default().to_string())
        } else {
            let rendered = interpolate_with_mode(msg, vars, UnresolvedMode::Empty)?;
            Err(TranspileError::EnvInterpolation {
                variable: name.to_string(),
                message: if rendered.is_empty() {
                    "variable is unset or empty".to_string()
                } else {
                    rendered
                },
            })
        }
    } else if let Some(msg) = rest.strip_prefix('?') {
        if is_set {
            Ok(val.unwrap_or_default().to_string())
        } else {
            let rendered = interpolate_with_mode(msg, vars, UnresolvedMode::Empty)?;
            Err(TranspileError::EnvInterpolation {
                variable: name.to_string(),
                message: if rendered.is_empty() {
                    "variable is not set".to_string()
                } else {
                    rendered
                },
            })
        }
    } else if let Some(alt) = rest.strip_prefix(":+") {
        if is_non_empty {
            interpolate_with_mode(alt, vars, mode)
        } else {
            Ok(String::new())
        }
    } else if let Some(alt) = rest.strip_prefix('+') {
        if is_set {
            interpolate_with_mode(alt, vars, mode)
        } else {
            Ok(String::new())
        }
    } else {
        Ok(raw_expr.to_string())
    }
}

fn is_var_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_var_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dotenv_features() {
        let input = "\u{feff}# top comment\n\
            FOO=bar\n\
            export BAZ=\"hello\\nworld\" # trailing ignored\n\
            SINGLE='literal $FOO \\n'\n\
            UNQUOTED=prefix_${FOO} # inline comment\n\
            HASH_NO_SPACE=abc#def\n\
            ESCAPED=\"cost=\\$10\"\n\
            EMPTY=\n";
        let env = parse_dotenv(input).unwrap();
        assert_eq!(env["FOO"], "bar");
        assert_eq!(env["BAZ"], "hello\nworld");
        assert_eq!(env["SINGLE"], "literal $FOO \\n");
        assert_eq!(env["UNQUOTED"], "prefix_bar");
        assert_eq!(env["HASH_NO_SPACE"], "abc#def");
        assert_eq!(env["ESCAPED"], "cost=$10");
        assert_eq!(env["EMPTY"], "");
    }

    #[test]
    fn interpolation_operators() {
        let mut vars = BTreeMap::new();
        vars.insert("HOST".into(), "db.local".into());
        vars.insert("EMPTY".into(), "".into());

        assert_eq!(
            interpolate("postgres://$HOST:${PORT:-5432}/app", &vars).unwrap(),
            "postgres://db.local:5432/app"
        );
        assert_eq!(
            interpolate("${EMPTY:-fallback}", &vars).unwrap(),
            "fallback"
        );
        assert_eq!(interpolate("${EMPTY-fallback}", &vars).unwrap(), "");
        assert_eq!(interpolate("${HOST:+yes}", &vars).unwrap(), "yes");
        assert_eq!(interpolate("${EMPTY:+yes}", &vars).unwrap(), "");
        assert_eq!(interpolate("${EMPTY+yes}", &vars).unwrap(), "yes");
        assert_eq!(interpolate("$$LITERAL", &vars).unwrap(), "$LITERAL");
        assert!(interpolate("${MISSING:?must be set}", &vars).is_err());
        assert!(interpolate("${EMPTY:?must be non-empty}", &vars).is_err());
        assert_eq!(interpolate("${EMPTY?unset only}", &vars).unwrap(), "");
        assert_eq!(
            interpolate_with_mode("${UNKNOWN}", &vars, UnresolvedMode::Preserve).unwrap(),
            "${UNKNOWN}"
        );
        assert!(interpolate_with_mode("${UNKNOWN}", &vars, UnresolvedMode::Error).is_err());
    }

    #[test]
    fn load_env_files_handles_optional_and_required() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join("app.env");
        std::fs::write(&env_path, "APP_ENV=staging\nPORT=9000\n").unwrap();

        let entries = vec![
            EnvFileEntry::Path("app.env".into()),
            EnvFileEntry::Detailed {
                path: "missing-optional.env".into(),
                required: Some(false),
                format: None,
                extra: BTreeMap::new(),
            },
        ];
        let loaded = load_env_files(Some(dir.path()), &entries, &BTreeMap::new()).unwrap();
        assert_eq!(loaded["APP_ENV"], "staging");
        assert_eq!(loaded["PORT"], "9000");

        let required_missing = vec![EnvFileEntry::Path("missing.env".into())];
        assert!(load_env_files(Some(dir.path()), &required_missing, &BTreeMap::new()).is_err());
    }
}
