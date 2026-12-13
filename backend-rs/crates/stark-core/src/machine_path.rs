//! Machine path parsing — shared by the machine file endpoints
//! (stark-server) and the machine tools (stark-core), ported from
//! upstream `Environment` path resolution (`gpu:/work`, `win:C:/…`,
//! `wrk_<id>:/…`, `local:…`, `~/…`).

use std::path::PathBuf;

pub fn valid_machine_name(name: &str) -> bool {
    // ^[a-z][a-z0-9-]{1,62}$ and not "local" (upstream Machine.Name).
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    name.len() >= 2
        && name.len() <= 63
        && name != "local"
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

// ---------------------------------------------------------------------------
// Machine paths

#[derive(Debug, Clone, PartialEq)]
pub enum MachinePath {
    /// Server-local absolute path (incl. Windows drive forms).
    Local(PathBuf),
    /// `{machine}:/abs` or `{machine}:~/...` on a paired machine.
    Machine { name: String, inner: String },
    /// `wrk_<id>:/rel` inside a Stark workspace.
    Workspace { id: String, rel: String },
}

pub fn parse_machine_path(raw: &str) -> Result<MachinePath, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("path is empty".to_string());
    }
    // Windows drive: C:/... or C:\...
    let bytes = raw.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
    {
        return Ok(MachinePath::Local(PathBuf::from(raw.replace('\\', "/"))));
    }
    if let Some((prefix, rest)) = raw.split_once(':') {
        if valid_machine_name(prefix) && prefix != "local" {
            if let Some(id) = prefix.strip_prefix("wrk_") {
                let _ = id;
                return Ok(MachinePath::Workspace {
                    id: prefix.to_string(),
                    rel: rest.trim_start_matches('/').to_string(),
                });
            }
            return Ok(MachinePath::Machine {
                name: prefix.to_string(),
                inner: rest.to_string(),
            });
        }
        if prefix == "local" {
            return Ok(MachinePath::Local(
                rest.strip_prefix("~/")
                    .map(|rel| home_dir().join(rel.replace('/', std::path::MAIN_SEPARATOR_STR)))
                    .unwrap_or_else(|| PathBuf::from(rest)),
            ));
        }
    }
    if let Some(rel) = raw.strip_prefix("~/") {
        return Ok(MachinePath::Local(
            home_dir().join(rel.replace('/', std::path::MAIN_SEPARATOR_STR)),
        ));
    }
    if raw.starts_with('/') || raw.starts_with('\\') || std::path::Path::new(raw).is_absolute() {
        return Ok(MachinePath::Local(PathBuf::from(raw)));
    }
    Err(format!(
        "path must be an absolute machine or workspace path: {raw}"
    ))
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}
