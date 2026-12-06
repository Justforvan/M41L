//! Production-source scanner for denylisted `tracing::` fields and message interpolation.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::{read, repo_root};

/// Expected runtime denylist; the audit also parses `logging/redact.rs` and asserts equality.
const EXPECTED_SENSITIVE_FIELD_NAMES: [&str; 17] = [
    "password",
    "secret",
    "token",
    "credential",
    "subject",
    "from",
    "to",
    "cc",
    "bcc",
    "address",
    "email",
    "body",
    "text",
    "query",
    "filename",
    "path",
    "url",
];

const TRACING_MACROS: [&str; 12] = [
    "trace",
    "debug",
    "info",
    "warn",
    "error",
    "event",
    "trace_span",
    "debug_span",
    "info_span",
    "warn_span",
    "error_span",
    "span",
];

#[test]
fn audit_denylist_matches_runtime_sensitive_field_names() {
    assert_eq!(
        runtime_sensitive_field_names(),
        EXPECTED_SENSITIVE_FIELD_NAMES.map(str::to_owned).to_vec()
    );
}

#[test]
fn scanner_skips_only_test_modules_and_keeps_scanning_production() {
    let source = r#"
fn before() {
    tracing::info!(target: "audit", account_id = %id);
}
#[cfg(test)]
mod tests;
fn production() {
    tracing::warn!(target: "audit", subject = %subject);
}
#[cfg(test)]
mod inline_tests {
    fn ignored() {
        tracing::info!(target: "audit", password = "sentinel");
    }
}
fn after() {
    tracing::info!(target: "audit", url = %url);
}
"#;
    assert_eq!(sensitive_field_names_in(source), ["subject", "url"]);
}

#[test]
fn scanner_handles_brace_and_bracket_macro_delimiters() {
    let source = r#"
fn brace() {
    tracing::warn! { subject = %subject, "event" };
}
fn bracket() {
    tracing::warn! [ from_address = %from, "event" ];
}
"#;
    assert_eq!(
        sensitive_field_names_in(source),
        ["subject", "from_address"]
    );
}

#[test]
fn scanner_flags_sensitive_message_interpolation() {
    let source = r#"
fn capture() {
    tracing::warn!("auth failed {email_address}");
}
fn positional() {
    tracing::warn!("{}", subject);
}
fn explicit_positional() {
    tracing::warn!("{1}", account_id, remote_image_url);
}
fn borrowed() {
    tracing::warn!("{}", &subject);
}
fn member() {
    tracing::warn!("{msg.subject}");
}
fn method_receiver() {
    tracing::warn!("{}", subject.as_str());
}
fn allowed() {
    tracing::warn!("{}", account_id);
}
fn escaped_braces() {
    tracing::info!("{{literal}} {count}");
}
"#;
    assert_eq!(
        sensitive_message_names_in(source),
        [
            "email_address",
            "subject",
            "remote_image_url",
            "subject",
            "subject",
            "subject"
        ]
    );
}

#[test]
fn production_tracing_calls_never_log_sensitive_field_names_or_messages() {
    let root = repo_root();
    let denylist = runtime_sensitive_field_names();
    let mut calls = 0usize;
    let mut violations = Vec::new();

    for path in production_source_files(&root) {
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("cannot read {}: {err}", path.display()));
        let production = source_without_test_modules(&text);
        for (offset, body) in tracing_invocations(&production) {
            calls += 1;
            let line = production[..offset]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count()
                + 1;
            let relative = path.strip_prefix(&root).unwrap_or(&path);
            for argument in top_level_arguments(body) {
                let Some(name) = field_name(argument) else {
                    continue;
                };
                if is_sensitive_name(name, &denylist) {
                    violations.push(format!(
                        "{}:{line} logs sensitive field `{name}`",
                        relative.display()
                    ));
                }
            }
            for name in sensitive_message_names(body, &denylist) {
                violations.push(format!(
                    "{}:{line} interpolates sensitive value `{name}`",
                    relative.display()
                ));
            }
        }
    }

    assert!(calls > 0, "source audit found no production tracing calls");
    assert!(
        violations.is_empty(),
        "production tracing calls leak sensitive values:\n{}",
        violations.join("\n")
    );
}

fn production_source_files(root: &Path) -> Vec<PathBuf> {
    let all = all_source_files(root);
    let test_only = declared_test_module_files(&all);
    all.into_iter()
        .filter(|path| !test_only.contains(path))
        .collect()
}

fn all_source_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let crates_dir = root.join("crates");
    let entries = fs::read_dir(&crates_dir)
        .unwrap_or_else(|err| panic!("cannot read {}: {err}", crates_dir.display()));
    for entry in entries {
        let entry =
            entry.unwrap_or_else(|err| panic!("bad entry in {}: {err}", crates_dir.display()));
        let src = entry.path().join("src");
        if src.is_dir() {
            files.extend(rust_files(&src));
        }
    }
    files.sort();
    files
}

/// Files reached only through a `#[cfg(test)] mod name;` declaration are test-only and
/// stay out of the production tracing audit.
fn declared_test_module_files(all: &[PathBuf]) -> HashSet<PathBuf> {
    let mut test_only = HashSet::new();
    for path in all {
        let Ok(source) = fs::read_to_string(path) else {
            continue;
        };
        let mut search_from = 0;
        while let Some(found) = source[search_from..].find("#[cfg(test)]") {
            let after_attribute = search_from + found + "#[cfg(test)]".len();
            let cursor = skip_whitespace(&source, after_attribute);
            if !source[cursor..].starts_with("mod") {
                search_from = after_attribute;
                continue;
            }
            let after_mod = cursor + "mod".len();
            if source[after_mod..]
                .chars()
                .next()
                .is_some_and(|character| character.is_ascii_alphanumeric() || character == '_')
            {
                search_from = after_attribute;
                continue;
            }
            let name_start = skip_whitespace(&source, after_mod);
            if let Some(name) = parse_ident(&source[name_start..]) {
                let after_name = skip_whitespace(&source, name_start + name.len());
                if source.as_bytes().get(after_name) == Some(&b';') {
                    let parent = path.parent().expect("module file parent");
                    let module_dir = if path.file_name().is_some_and(|file| file == "mod.rs") {
                        parent.to_path_buf()
                    } else {
                        parent.join(path.file_stem().expect("module file stem"))
                    };
                    for candidate in [
                        module_dir.join(format!("{name}.rs")),
                        module_dir.join(name).join("mod.rs"),
                    ] {
                        if candidate.exists() {
                            test_only.insert(candidate);
                        }
                    }
                }
            }
            search_from = after_attribute;
        }
    }
    test_only
}

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .unwrap_or_else(|err| panic!("cannot read {}: {err}", dir.display()));
        for entry in entries {
            let entry =
                entry.unwrap_or_else(|err| panic!("bad entry in {}: {err}", dir.display()));
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn runtime_sensitive_field_names() -> Vec<String> {
    let source = read("crates/mail-core/src/logging/redact.rs");
    let marker = "pub const SENSITIVE_FIELD_NAMES";
    let start = source
        .find(marker)
        .unwrap_or_else(|| panic!("{marker} missing from logging/redact.rs"));
    let equals = source[start..]
        .find('=')
        .map(|offset| start + offset)
        .unwrap_or_else(|| panic!("SENSITIVE_FIELD_NAMES has no assignment"));
    let open = source[equals..]
        .find('[')
        .map(|offset| equals + offset)
        .unwrap_or_else(|| panic!("SENSITIVE_FIELD_NAMES has no array"));
    let close = source[open..]
        .find(']')
        .map(|offset| open + offset)
        .unwrap_or_else(|| panic!("SENSITIVE_FIELD_NAMES array is unterminated"));
    source[open + 1..close]
        .split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

fn is_sensitive_name(name: &str, denylist: &[String]) -> bool {
    let name = name.strip_prefix("r#").unwrap_or(name);
    if denylist
        .iter()
        .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
    {
        return true;
    }
    name.split(['_', '.', '-']).any(|component| {
        denylist
            .iter()
            .any(|sensitive| component.eq_ignore_ascii_case(sensitive))
    })
}

fn sensitive_field_names_in(source: &str) -> Vec<String> {
    let denylist = runtime_sensitive_field_names();
    let production = source_without_test_modules(source);
    tracing_invocations(&production)
        .into_iter()
        .flat_map(|(_, body)| top_level_arguments(body))
        .filter_map(field_name)
        .filter(|name| is_sensitive_name(name, &denylist))
        .map(str::to_owned)
        .collect()
}

fn sensitive_message_names_in(source: &str) -> Vec<String> {
    let denylist = runtime_sensitive_field_names();
    let production = source_without_test_modules(source);
    tracing_invocations(&production)
        .into_iter()
        .flat_map(|(_, body)| sensitive_message_names(body, &denylist))
        .collect()
}

fn sensitive_message_names(body: &str, denylist: &[String]) -> Vec<String> {
    let arguments = top_level_arguments(body);
    let mut positional = Vec::new();
    let mut formats = Vec::new();

    for argument in arguments {
        let argument = argument.trim();
        if argument.is_empty()
            || field_name(argument).is_some()
            || argument.starts_with("target:")
            || argument.starts_with("parent:")
            || argument.starts_with("Level::")
        {
            continue;
        }
        if let Some(format) = string_literal(argument) {
            formats.push(format);
        } else {
            positional.push(argument);
        }
    }

    let mut names = Vec::new();
    for format in formats {
        for name in format_references(format, &positional) {
            if is_sensitive_name(name, denylist) {
                names.push(name.to_owned());
            }
        }
    }
    names
}

/// Returns the identifiers referenced by a Rust format string, including implicit
/// (`{}`) and explicit (`{0}`) positional placeholders.
fn format_references<'a>(format: &'a str, positional: &'a [&'a str]) -> Vec<&'a str> {
    let bytes = format.as_bytes();
    let mut references = Vec::new();
    let mut implicit_index = 0usize;
    let mut index = 0usize;

    while index < bytes.len() {
        if bytes[index] != b'{' {
            index += 1;
            continue;
        }
        if bytes.get(index + 1) == Some(&b'{') {
            index += 2;
            continue;
        }
        let Some(close_offset) = format[index..].find('}') else {
            break;
        };
        let close = index + close_offset;
        let placeholder = &format[index + 1..close];
        let name_part = placeholder.split(':').next().unwrap_or("").trim();

        if name_part.is_empty() {
            if let Some(argument) = positional.get(implicit_index) {
                references.extend(reference_names(argument));
            }
            implicit_index += 1;
        } else if name_part.bytes().all(|byte| byte.is_ascii_digit()) {
            if let Ok(position) = name_part.parse::<usize>()
                && let Some(argument) = positional.get(position)
            {
                references.extend(reference_names(argument));
            }
        } else {
            references.extend(reference_names(name_part));
        }

        index = close + 1;
    }

    references
}

/// Returns the identifier segments of a placeholder argument or named reference,
/// ignoring borrow/deref prefixes, path separators, and method-call segments.
fn reference_names(reference: &str) -> Vec<&str> {
    let mut reference = reference.trim();
    while let Some(rest) = reference
        .strip_prefix('&')
        .or_else(|| reference.strip_prefix('*'))
    {
        reference = rest.trim_start();
    }

    let mut names = Vec::new();
    for path in reference.split("::") {
        for segment in path.split('.') {
            let segment = segment.trim();
            let segment = segment.strip_prefix("r#").unwrap_or(segment);
            if segment.contains('(') || segment.contains(')') {
                continue;
            }
            if let Some(name) = parse_ident(segment)
                && name.len() == segment.len()
            {
                names.push(name);
            }
        }
    }
    names
}

fn string_literal(argument: &str) -> Option<&str> {
    let rest = argument.trim().strip_prefix('"')?;
    let mut escaped = false;
    for (index, character) in rest.char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '"' {
            return Some(&rest[..index]);
        }
    }
    None
}

fn source_without_test_modules(source: &str) -> String {
    let mut masked = source.as_bytes().to_vec();
    let mut search_from = 0;

    while let Some(found) = source[search_from..].find("#[cfg(test)]") {
        let attribute_start = search_from + found;
        let after_attribute = attribute_start + "#[cfg(test)]".len();
        if let Some((start, end)) = test_module_range(source, attribute_start, after_attribute) {
            for byte in &mut masked[start..end] {
                if *byte != b'\n' {
                    *byte = b' ';
                }
            }
            search_from = end;
        } else {
            search_from = after_attribute;
        }
    }

    String::from_utf8(masked).expect("masked source stays valid UTF-8")
}

fn test_module_range(
    source: &str,
    attribute_start: usize,
    after_attribute: usize,
) -> Option<(usize, usize)> {
    let cursor = skip_whitespace(source, after_attribute);
    if !source[cursor..].starts_with("mod") {
        return None;
    }
    let after_mod = cursor + "mod".len();
    if source[after_mod..]
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return None;
    }
    let name_start = skip_whitespace(source, after_mod);
    let name = parse_ident(&source[name_start..])?;
    let after_name = skip_whitespace(source, name_start + name.len());

    match source.as_bytes().get(after_name) {
        Some(b'{') => matching_delimiter(source, after_name, b'{', b'}')
            .map(|close| (attribute_start, close + 1)),
        Some(b';') => Some((attribute_start, after_name + 1)),
        _ => None,
    }
}

fn skip_whitespace(source: &str, from: usize) -> usize {
    source[from..]
        .char_indices()
        .find(|(_, character)| !character.is_whitespace())
        .map(|(offset, _)| from + offset)
        .unwrap_or(source.len())
}

/// Returns `(byte offset, macro argument body)` for each tracing event/span macro.
fn tracing_invocations(source: &str) -> Vec<(usize, &str)> {
    let mut invocations = Vec::new();
    let mut search_from = 0;

    while let Some(found) = source[search_from..].find("tracing::") {
        let start = search_from + found;
        let mut cursor = start + "tracing::".len();
        let Some(name) = parse_ident(&source[cursor..]) else {
            search_from = cursor;
            continue;
        };
        cursor += name.len();
        if !TRACING_MACROS.contains(&name) {
            search_from = cursor;
            continue;
        }

        let rest = &source[cursor..];
        let Some(bang) = rest.find('!') else {
            break;
        };
        if !rest[..bang].trim().is_empty() {
            search_from = cursor;
            continue;
        }

        let after_bang = cursor + bang + 1;
        let open = skip_whitespace(source, after_bang);
        let Some((open_byte, close_byte)) = source
            .as_bytes()
            .get(open)
            .and_then(|byte| match byte {
                b'(' => Some((b'(', b')')),
                b'{' => Some((b'{', b'}')),
                b'[' => Some((b'[', b']')),
                _ => None,
            })
        else {
            search_from = after_bang;
            continue;
        };
        let Some(close) = matching_delimiter(source, open, open_byte, close_byte) else {
            break;
        };
        invocations.push((start, &source[open + 1..close]));
        search_from = close + 1;
    }

    invocations
}

fn parse_ident(source: &str) -> Option<&str> {
    let end = source
        .find(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        .unwrap_or(source.len());
    (end > 0).then(|| &source[..end])
}

fn matching_delimiter(source: &str, open: usize, open_byte: u8, close_byte: u8) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut depth = 0usize;
    let mut index = open;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut in_string = false;
    let mut in_char = false;
    let mut escaped = false;

    while index < bytes.len() {
        let byte = bytes[index];
        if in_line_comment {
            if byte == b'\n' {
                in_line_comment = false;
            }
        } else if in_block_comment {
            if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                in_block_comment = false;
                index += 1;
            }
        } else if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if in_char {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'\'' {
                in_char = false;
            }
        } else {
            match byte {
                b'/' if bytes.get(index + 1) == Some(&b'/') => {
                    in_line_comment = true;
                    index += 1;
                }
                b'/' if bytes.get(index + 1) == Some(&b'*') => {
                    in_block_comment = true;
                    index += 1;
                }
                b'"' => in_string = true,
                b'\'' if looks_like_char_literal(bytes, index) => in_char = true,
                _ if byte == open_byte => depth += 1,
                _ if byte == close_byte => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(index);
                    }
                }
                _ => {}
            }
        }
        index += 1;
    }

    None
}

fn top_level_arguments(body: &str) -> Vec<&str> {
    let bytes = body.as_bytes();
    let mut arguments = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut index = 0usize;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut in_string = false;
    let mut in_char = false;
    let mut escaped = false;

    while index < bytes.len() {
        let byte = bytes[index];
        if in_line_comment {
            if byte == b'\n' {
                in_line_comment = false;
            }
        } else if in_block_comment {
            if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                in_block_comment = false;
                index += 1;
            }
        } else if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if in_char {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'\'' {
                in_char = false;
            }
        } else {
            match byte {
                b'/' if bytes.get(index + 1) == Some(&b'/') => {
                    in_line_comment = true;
                    index += 1;
                }
                b'/' if bytes.get(index + 1) == Some(&b'*') => {
                    in_block_comment = true;
                    index += 1;
                }
                b'"' => in_string = true,
                b'\'' if looks_like_char_literal(bytes, index) => in_char = true,
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    arguments.push(&body[start..index]);
                    start = index + 1;
                }
                _ => {}
            }
        }
        index += 1;
    }

    arguments.push(&body[start..]);
    arguments
}

fn looks_like_char_literal(bytes: &[u8], index: usize) -> bool {
    if bytes.get(index + 1) == Some(&b'\\') {
        bytes[index + 1..]
            .iter()
            .take(8)
            .any(|byte| *byte == b'\'')
    } else {
        bytes.get(index + 2) == Some(&b'\'')
    }
}

/// Extracts the structured field name from one top-level macro argument.
fn field_name(argument: &str) -> Option<&str> {
    let argument = argument.trim();
    if argument.is_empty()
        || argument.starts_with('"')
        || argument.starts_with("r\"")
        || argument.starts_with("r#\"")
    {
        return None;
    }
    let argument = argument.strip_prefix("r#").unwrap_or(argument);

    if let Some(rest) = argument.strip_prefix('?').or_else(|| argument.strip_prefix('%')) {
        return parse_ident(rest.trim());
    }

    let name = parse_ident(argument)?;
    let rest = argument[name.len()..].trim_start();
    if rest.starts_with('=') && !rest.starts_with("==") {
        Some(name)
    } else {
        None
    }
}
