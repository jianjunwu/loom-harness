//! Minimal hand-written glob matcher so permission rules can match shell
//! commands and file paths without pulling in a dependency. Command patterns
//! treat `*` as free text (it crosses `/`), while path patterns treat `/` as a
//! segment boundary unless doubled as `**`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GlobMode {
    /// Shell commands: `*` matches any sequence (including `/`), `?` one char.
    Command,
    /// File paths: `*` stays within one segment, `?` one non-`/` char, `**`
    /// crosses segments (`**/` also matches zero segments).
    Path,
}

pub(crate) fn glob_match(pattern: &str, text: &str, mode: GlobMode) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut memo = vec![vec![None; text.len() + 1]; pattern.len() + 1];
    match_at(&pattern, &text, 0, 0, mode, &mut memo)
}

/// Escape glob metacharacters (`\`, `*`, `?`) so the result matches only the
/// literal input text in either glob mode.
pub fn escape_glob(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | '*' | '?') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// Memoized recursive matcher. `(pi, ti)` is the next pattern/text position;
/// memoization keeps backtracking over multiple wildcards polynomial instead of
/// exponential on adversarial patterns.
fn match_at(
    pattern: &[char],
    text: &[char],
    pi: usize,
    ti: usize,
    mode: GlobMode,
    memo: &mut [Vec<Option<bool>>],
) -> bool {
    if let Some(result) = memo[pi][ti] {
        return result;
    }
    let result = if pi == pattern.len() {
        ti == text.len()
    } else if pattern[pi] == '\\' {
        if pi + 1 < pattern.len() {
            ti < text.len()
                && pattern[pi + 1] == text[ti]
                && match_at(pattern, text, pi + 2, ti + 1, mode, memo)
        } else {
            // A trailing lone backslash matches a literal backslash.
            ti < text.len()
                && text[ti] == '\\'
                && match_at(pattern, text, pi + 1, ti + 1, mode, memo)
        }
    } else if pattern[pi] == '*' {
        match_star(pattern, text, pi, ti, mode, memo)
    } else if pattern[pi] == '?' {
        ti < text.len()
            && (mode == GlobMode::Command || text[ti] != '/')
            && match_at(pattern, text, pi + 1, ti + 1, mode, memo)
    } else {
        ti < text.len()
            && pattern[pi] == text[ti]
            && match_at(pattern, text, pi + 1, ti + 1, mode, memo)
    };
    memo[pi][ti] = Some(result);
    result
}

fn match_star(
    pattern: &[char],
    text: &[char],
    pi: usize,
    ti: usize,
    mode: GlobMode,
    memo: &mut [Vec<Option<bool>>],
) -> bool {
    let is_double = mode == GlobMode::Path && pi + 1 < pattern.len() && pattern[pi + 1] == '*';
    if is_double {
        // Collapse any run of stars into one `**` token.
        let mut end = pi + 2;
        while end < pattern.len() && pattern[end] == '*' {
            end += 1;
        }
        if end < pattern.len() && pattern[end] == '/' {
            // `**/` matches zero or more whole segments. Either skip the token
            // entirely (including its slash) or consume one whole segment up
            // to and including the next `/`, so the following pattern element
            // always starts at a segment boundary rather than mid-segment.
            if match_at(pattern, text, end + 1, ti, mode, memo) {
                return true;
            }
            let mut pos = ti;
            while pos < text.len() {
                if text[pos] == '/' {
                    return match_at(pattern, text, pi, pos + 1, mode, memo);
                }
                pos += 1;
            }
            return false;
        }
        // Trailing or embedded `**` matches any sequence including `/`.
        return match_at(pattern, text, end, ti, mode, memo)
            || (ti < text.len() && match_at(pattern, text, pi, ti + 1, mode, memo));
    }
    // Single `*`: skips the token or consumes one character. In path mode it
    // cannot consume `/`, so it stays within one path segment.
    match_at(pattern, text, pi + 1, ti, mode, memo)
        || (ti < text.len()
            && (mode == GlobMode::Command || text[ti] != '/')
            && match_at(pattern, text, pi, ti + 1, mode, memo))
}

#[cfg(test)]
mod tests {
    use super::{GlobMode, glob_match};

    #[test]
    fn double_star_slash_aligns_to_segment_boundaries() {
        assert!(!glob_match("**/foo", "barfoo", GlobMode::Path));
        assert!(
            !glob_match("src/**/foo.rs", "src/notfoo.rs", GlobMode::Path),
            "**/ must not start inside a segment"
        );
        assert!(
            !glob_match("src/**/tests/**", "src/notests/file.rs", GlobMode::Path),
            "**/ must not match a suffix of a segment"
        );
        assert!(glob_match("**/foo", "foo", GlobMode::Path));
        assert!(glob_match("**/foo", "a/b/foo", GlobMode::Path));
        assert!(glob_match("src/**/foo.rs", "src/foo.rs", GlobMode::Path));
        assert!(glob_match(
            "src/**/foo.rs",
            "src/a/b/foo.rs",
            GlobMode::Path
        ));
        assert!(glob_match(
            "src/**/tests/**",
            "src/tests/file.rs",
            GlobMode::Path
        ));
        assert!(glob_match(
            "src/**/tests/**",
            "src/a/tests/b/file.rs",
            GlobMode::Path
        ));
    }
}
