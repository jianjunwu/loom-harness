//! Provider-safe names for MCP tools.

/// Provider tool names are limited to 64 characters of `[A-Za-z0-9_-]`.
/// MCP names are also used as code identifiers, so everything except
/// `[A-Za-z0-9_]` is replaced with `_`.
pub const MAX_TOOL_NAME_LENGTH: usize = 64;

const HASH_LENGTH: usize = 8;

pub fn sanitize_tool_name(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn short_hash(input: &str) -> String {
    use std::fmt::Write as _;
    let digest = ring::digest::digest(&ring::digest::SHA256, input.as_bytes());
    let mut out = String::with_capacity(HASH_LENGTH);
    for byte in &digest.as_ref()[..HASH_LENGTH / 2] {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hashed_name(sanitized: &str, hash_key: &str) -> String {
    let hash = short_hash(hash_key);
    let keep = MAX_TOOL_NAME_LENGTH - hash.len() - 1;
    let prefix: String = sanitized.chars().take(keep).collect();
    format!("{prefix}_{hash}")
}

/// Sanitize a tool name and shorten it with a hash suffix when it exceeds the
/// provider limit. Used when no server/tool split is available for hashing.
pub fn sanitize_and_bound_tool_name(raw: &str) -> String {
    let sanitized = sanitize_tool_name(raw);
    if sanitized.len() <= MAX_TOOL_NAME_LENGTH {
        sanitized
    } else {
        hashed_name(&sanitized, raw)
    }
}

/// Provider-safe name `mcp__<server>__<tool>` sanitized to `[A-Za-z0-9_]` and
/// shortened with a hash suffix when too long or when `is_taken` reports a
/// collision.
///
/// Sanitizing can map two tools to one name (`a-b` and `a_b`); callers pass an
/// `is_taken` predicate that reports names already used by a different tool so
/// colliding tools all receive the hash suffix deterministically.
pub fn create_mcp_tool_name(server: &str, tool: &str, is_taken: impl Fn(&str) -> bool) -> String {
    let name = sanitize_tool_name(&format!("mcp__{server}__{tool}"));
    if name.len() <= MAX_TOOL_NAME_LENGTH && !is_taken(&name) {
        return name;
    }
    hashed_name(&name, &format!("{server}\0{tool}"))
}

/// Namespace shared by all tools of a server (`mcp__<server>` sanitized).
pub fn mcp_namespace(server: &str) -> String {
    format!("mcp__{}", sanitize_tool_name(server))
}
