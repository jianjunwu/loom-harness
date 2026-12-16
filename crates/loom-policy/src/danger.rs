use serde_json::Value;

/// Inspect a tool call's arguments for shell commands with high-risk shapes.
/// The heuristic is deliberately string/token based: it is a prompt for human
/// approval, not a security boundary, so it must stay dependency-free and
/// deterministic.
pub fn dangerous_command_reason(arguments: &Value) -> Option<String> {
    let command = extract_command(arguments)?;
    let lower = command.to_lowercase();
    let tokens = shell_tokens(&lower);
    if tokens.is_empty() {
        return None;
    }
    let normalized = normalize_shell(&lower);

    if is_recursive_rm_matching(&tokens, is_root_or_home_target) {
        return Some("recursive removal of root or home".to_string());
    }
    if is_recursive_rm_matching(&tokens, is_system_dir_target) {
        return Some("recursive removal of system directory".to_string());
    }
    if is_sudo_command(&tokens, &normalized) {
        return Some("privilege escalation via sudo".to_string());
    }
    if tokens.iter().any(|t| t.starts_with("mkfs")) {
        return Some("filesystem formatting".to_string());
    }
    if tokens.iter().any(|t| t.starts_with("dd")) && tokens.iter().any(|t| t.starts_with("if=")) {
        return Some("raw disk write with dd".to_string());
    }
    if lower.contains(":(){") {
        return Some("fork bomb".to_string());
    }
    if pipes_download_into_shell(&normalized) {
        return Some("pipes downloaded content into a shell".to_string());
    }
    if normalized.contains("> /dev/sd")
        || normalized.contains(">/dev/sd")
        || normalized.contains("of=/dev/sd")
    {
        return Some("write to raw block device".to_string());
    }
    if is_recursive_chmod_777_root(&normalized) {
        return Some("recursive permission change on root".to_string());
    }
    None
}

fn extract_command(arguments: &Value) -> Option<&str> {
    if let Some(s) = arguments.get("command").and_then(Value::as_str) {
        return Some(s);
    }
    arguments.as_str()
}

/// Quoted or wrapped arguments (`rm -rf "/"`, `sh -c 'rm -rf ~'`) must still
/// match, so tokens are compared after stripping shell punctuation.
fn strip_token_punctuation(token: &str) -> &str {
    token.trim_matches(|c| matches!(c, '"' | '\'' | '`' | ';' | '(' | ')' | ','))
}

fn is_operator(ch: char) -> bool {
    matches!(ch, ';' | '&' | '|' | '\n' | '\r' | '(' | ')' | ',')
}

/// Split the lowercase command into words, treating attached shell operators
/// (`ls;sudo id`, `rm -rf /&&echo hi`) as token boundaries so dangerous
/// commands after an operator are still analyzed individually.
fn shell_tokens(lower: &str) -> Vec<&str> {
    lower
        .split(|c: char| c.is_whitespace() || is_operator(c))
        .map(strip_token_punctuation)
        .filter(|token| !token.is_empty())
        .collect()
}

/// Whitespace-normalized command with quotes/punctuation stripped and shell
/// separators spaced out (`|` stays visible so pipe-to-shell patterns match).
fn normalize_shell(lower: &str) -> String {
    let mut spaced = String::with_capacity(lower.len() + 8);
    for ch in lower.chars() {
        if is_operator(ch) {
            spaced.push(' ');
            if ch == '|' {
                spaced.push('|');
                spaced.push(' ');
            }
        } else {
            spaced.push(ch);
        }
    }
    spaced
        .split_whitespace()
        .map(strip_token_punctuation)
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn basename(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

fn is_root_or_home_target(token: &str) -> bool {
    matches!(
        token,
        "/" | "/*"
            | "~"
            | "~/"
            | "~/*"
            | "$home"
            | "$home/"
            | "$home/*"
            | "${home}"
            | "${home}/"
            | "${home}/*"
            | "/."
    )
}

const SYSTEM_DIR_PREFIXES: [&str; 10] = [
    "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/dev", "/proc", "/sys",
];

fn is_system_dir_target(token: &str) -> bool {
    SYSTEM_DIR_PREFIXES.iter().any(|root| {
        token == *root
            || token
                .strip_prefix(root)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn is_recursive_rm_matching(tokens: &[&str], target_matches: impl Fn(&str) -> bool) -> bool {
    let has_rm = tokens.iter().any(|t| basename(t) == "rm");
    if !has_rm {
        return false;
    }
    let has_recursive_flag = tokens.iter().any(|t| t.starts_with('-') && t.contains('r'));
    let has_target = tokens
        .iter()
        .any(|t| !t.starts_with('-') && basename(t) != "rm" && target_matches(t));
    has_recursive_flag && has_target
}

fn is_sudo_command(tokens: &[&str], normalized: &str) -> bool {
    tokens.first() == Some(&"sudo") || normalized.contains(" sudo ")
}

fn pipes_download_into_shell(normalized: &str) -> bool {
    let downloads = normalized.contains("curl ") || normalized.contains("wget ");
    if !downloads {
        return false;
    }
    ["| sh", "| bash", "|sh", "|bash"]
        .iter()
        .any(|needle| normalized.contains(needle))
}

fn is_recursive_chmod_777_root(normalized: &str) -> bool {
    let needle = "chmod -r 777 /";
    let Some(pos) = normalized.find(needle) else {
        return false;
    };
    let rest = &normalized[pos + needle.len()..];
    rest.is_empty() || rest.starts_with(' ') || rest.starts_with(';')
}
