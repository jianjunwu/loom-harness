use std::collections::BTreeMap;

/// Result of parsing a resource markdown file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedMarkdown {
    /// `None` when the file does not start with a frontmatter delimiter.
    pub(crate) frontmatter: Option<BTreeMap<String, String>>,
    pub(crate) body: String,
}

/// Minimal YAML-like frontmatter parser. Only flat top-level `key: value`
/// lines are supported: nested mappings, lists, and multiline values are
/// intentionally out of scope because resource files only need flat metadata.
pub(crate) fn parse_markdown(input: &str) -> Result<ParsedMarkdown, String> {
    let mut lines = input.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Ok(ParsedMarkdown {
            frontmatter: None,
            body: String::new(),
        });
    };
    if strip_line_ending(first) != "---" {
        return Ok(ParsedMarkdown {
            frontmatter: None,
            body: normalize_body(input),
        });
    }

    let mut frontmatter = BTreeMap::new();
    let mut consumed = first.len();
    for line in lines {
        let line_start = consumed;
        consumed += line.len();
        let stripped = strip_line_ending(line);
        if stripped == "---" {
            let content_end = line_start + stripped.len();
            return Ok(ParsedMarkdown {
                frontmatter: Some(frontmatter),
                body: normalize_body(&input[content_end..]),
            });
        }
        parse_field(stripped, &mut frontmatter)?;
    }
    Err("frontmatter is missing a closing `---` delimiter".to_string())
}

fn parse_field(line: &str, fields: &mut BTreeMap<String, String>) -> Result<(), String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Ok(());
    }
    let Some((key, value)) = trimmed.split_once(':') else {
        return Err(format!(
            "malformed frontmatter line (expected `key: value`): {trimmed}"
        ));
    };
    let key = key.trim();
    if key.is_empty() {
        return Err(format!("malformed frontmatter line (empty key): {trimmed}"));
    }
    fields.insert(key.to_string(), unquote(value.trim()).to_string());
    Ok(())
}

fn unquote(value: &str) -> &str {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let first = bytes[0];
        let last = bytes[value.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return &value[1..value.len() - 1];
        }
    }
    value
}

fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

/// Strip one leading line break (when present) and trailing whitespace while
/// preserving internal newlines.
fn normalize_body(raw: &str) -> String {
    let raw = if let Some(rest) = raw.strip_prefix("\r\n") {
        rest
    } else if let Some(rest) = raw.strip_prefix('\n') {
        rest
    } else {
        raw
    };
    raw.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quoted_values_comments_blanks_and_trims_body() {
        let input = "---\nname: \"alpha\"\ndescription: 'Quoted: value'\n# comment\n\nplain: value\n---\nLine one\n\nLine two\n\n";
        let parsed = parse_markdown(input).unwrap();
        let fields = parsed.frontmatter.unwrap();
        assert_eq!(fields.get("name").map(String::as_str), Some("alpha"));
        assert_eq!(
            fields.get("description").map(String::as_str),
            Some("Quoted: value")
        );
        assert_eq!(fields.get("plain").map(String::as_str), Some("value"));
        assert_eq!(fields.len(), 3);
        assert_eq!(parsed.body, "Line one\n\nLine two");
    }

    #[test]
    fn missing_closing_delimiter_is_an_error() {
        let err = parse_markdown("---\nname: alpha\n").unwrap_err();
        assert!(err.contains("closing"), "unexpected error: {err}");
    }

    #[test]
    fn line_without_colon_is_an_error() {
        let err = parse_markdown("---\nnot a field\n---\nbody").unwrap_err();
        assert!(err.contains("malformed"), "unexpected error: {err}");
    }

    #[test]
    fn without_frontmatter_whole_file_is_body() {
        let parsed = parse_markdown("\nHello {{name}}\n\n").unwrap();
        assert!(parsed.frontmatter.is_none());
        assert_eq!(parsed.body, "Hello {{name}}");
    }

    #[test]
    fn mismatched_quotes_are_preserved() {
        let parsed = parse_markdown("---\nname: \"alpha'\n---\n").unwrap();
        let fields = parsed.frontmatter.unwrap();
        assert_eq!(fields.get("name").map(String::as_str), Some("\"alpha'"));
        assert_eq!(parsed.body, "");
    }
}
