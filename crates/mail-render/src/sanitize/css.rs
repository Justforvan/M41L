//! `cssparser 0.38.0` inline-style and `<style>` stylesheet sanitizers for Native and Browser Fallback.

use cssparser::{Parser, Token};

use super::{MAX_CSS_DEPTH, extract_remote_http_url, find_ascii_case_insensitive, push_unique};

/// Sanitizes an inline CSS `style="..."` value using `cssparser 0.38.0`.
///
/// Extracts any `http`/`https` `url(...)` values into `extracted_remote_urls` and strips
/// `@import`, `position: fixed`/`sticky`, `behavior`, `-moz-binding`, `expression(...)`,
/// and any declaration referencing `url(...)`.
pub(super) fn sanitize_inline_style(
    raw_style: &str,
    extracted_remote_urls: &mut Vec<String>,
) -> String {
    let mut safe_decls = Vec::new();

    // Use cssparser to tokenize each `;`-delimited declaration accurately.
    for decl_slice in split_css_declarations(raw_style) {
        let decl_trimmed = strip_leading_css_comments(decl_slice);
        if decl_trimmed.is_empty() {
            continue;
        }
        // Strip `@import` or any at-rule embedded in inline style.
        if decl_trimmed.starts_with('@') {
            extract_urls_from_css_fragment(decl_trimmed, extracted_remote_urls);
            continue;
        }

        let Some((prop_raw, val_raw)) = decl_trimmed.split_once(':') else {
            continue;
        };
        let Some(prop) = parse_css_ident_lower(prop_raw) else {
            continue;
        };
        let val = val_raw.trim();
        if val.is_empty() {
            continue;
        }

        // Always inspect value tokens for `url(...)` so tracking pixels in CSS are extracted.
        let has_url_or_dangerous_fn = extract_urls_from_css_fragment(val, extracted_remote_urls);

        // Explicitly block dangerous properties and values.
        if matches!(prop.as_str(), "behavior" | "-moz-binding" | "position") {
            continue;
        }
        if has_url_or_dangerous_fn {
            continue;
        }

        safe_decls.push(format!("{prop}: {val}"));
    }

    safe_decls.join("; ")
}

/// Parses the first CSS identifier token (skipping comments/whitespace and decoding CSS hex
/// escapes) and returns it ASCII-lowercased.
fn parse_css_ident_lower(input: &str) -> Option<String> {
    let mut parser = Parser::new(input);
    match parser.next() {
        Ok(Token::Ident(ident)) => Some(ident.to_ascii_lowercase()),
        _ => None,
    }
}

/// Scans a CSS fragment with `cssparser 0.38.0`, extracting any `http`/`https` URLs from
/// `url(...)` tokens/functions and returning `true` if any `url(...)`, `expression(...)`,
/// `@import`, or bad URL token was encountered.
fn extract_urls_from_css_fragment(fragment: &str, out_urls: &mut Vec<String>) -> bool {
    let mut parser = Parser::new(fragment);
    scan_css_tokens(&mut parser, out_urls, 0)
}

fn scan_css_tokens(parser: &mut Parser<'_>, out_urls: &mut Vec<String>, depth: usize) -> bool {
    if depth > MAX_CSS_DEPTH {
        return true;
    }
    let mut found_unsafe = false;
    while let Ok(token) = parser.next_including_whitespace() {
        match token {
            Token::UnquotedUrl(u) => {
                found_unsafe = true;
                if let Some(remote) = extract_remote_http_url(u.as_ref()) {
                    push_unique(out_urls, remote);
                }
            }
            Token::BadUrl(_) => {
                found_unsafe = true;
            }
            Token::AtKeyword(kw) if kw.eq_ignore_ascii_case("import") => {
                found_unsafe = true;
            }
            Token::Function(name) => {
                let is_url = name.eq_ignore_ascii_case("url")
                    || name.eq_ignore_ascii_case("image-set")
                    || name.eq_ignore_ascii_case("-webkit-image-set");
                let is_expr = name.eq_ignore_ascii_case("expression");
                if is_url || is_expr {
                    found_unsafe = true;
                }
                let _ = parser.parse_nested_block(|nested| {
                    if is_url {
                        while let Ok(inner) = nested.next() {
                            match inner {
                                Token::QuotedString(s) | Token::UnquotedUrl(s) => {
                                    if let Some(remote) = extract_remote_http_url(s.as_ref()) {
                                        push_unique(out_urls, remote);
                                    }
                                }
                                Token::Function(inner_name)
                                    if inner_name.eq_ignore_ascii_case("url") =>
                                {
                                    let _ = nested.parse_nested_block(|url_nested| {
                                        while let Ok(url_tok) = url_nested.next() {
                                            if let Token::QuotedString(s) | Token::UnquotedUrl(s) =
                                                url_tok
                                                && let Some(remote) =
                                                    extract_remote_http_url(s.as_ref())
                                            {
                                                push_unique(out_urls, remote);
                                            }
                                        }
                                        Ok::<_, cssparser::ParseError<()>>(())
                                    });
                                }
                                _ => {}
                            }
                        }
                    } else if scan_css_tokens(nested, out_urls, depth + 1) {
                        found_unsafe = true;
                    }
                    Ok::<_, cssparser::ParseError<()>>(())
                });
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                let _ = parser.parse_nested_block(|nested| {
                    if scan_css_tokens(nested, out_urls, depth + 1) {
                        found_unsafe = true;
                    }
                    Ok::<_, cssparser::ParseError<()>>(())
                });
            }
            _ => {}
        }
    }
    found_unsafe
}

fn strip_leading_css_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        let Some(rest) = s.strip_prefix("/*") else {
            return s.trim_end();
        };
        match rest.find("*/") {
            Some(end) => s = &rest[end + 2..],
            None => return "",
        }
    }
}

/// Splits an inline CSS declaration list on top-level `;` while respecting comments, quotes, and parentheses.
fn split_css_declarations(raw: &str) -> Vec<&str> {
    let bytes = raw.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut paren_depth: usize = 0;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        match b {
            b'\'' | b'"' => quote = Some(b),
            b'(' => paren_depth = paren_depth.saturating_add(1),
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b';' if paren_depth == 0 => {
                parts.push(&raw[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < raw.len() {
        parts.push(&raw[start..]);
    }
    parts
}

/// Sanitizes a `<style>` stylesheet for Browser Fallback using `cssparser 0.38.0`.
///
/// Strips `@import`, `</style>` breakouts, `position: fixed`/`sticky`, `behavior`/`-moz-binding`,
/// `expression(...)`, and any declaration containing a non-`http`/`https` `url(...)`.
pub(super) fn sanitize_browser_fallback_stylesheet(raw_css: &str, depth: usize) -> String {
    if depth > MAX_CSS_DEPTH {
        return String::new();
    }
    let mut out = String::new();
    let bytes = raw_css.as_bytes();
    let mut i = 0;
    let mut stmt_start = 0;

    while i < bytes.len() {
        // Skip comments at top level.
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        // Skip quoted strings at top level.
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            let q = bytes[i];
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        match bytes[i] {
            b';' => {
                // Top-level statement (e.g. `@import ...;`, `@charset ...;`): strip all.
                i += 1;
                stmt_start = i;
            }
            b'{' => {
                let prelude = strip_leading_css_comments(&raw_css[stmt_start..i]).trim();
                let block_start = i + 1;
                let block_end = find_matching_brace(bytes, block_start);
                let body = &raw_css[block_start..block_end];
                i = (block_end + 1).min(bytes.len());
                stmt_start = i;

                if prelude.is_empty()
                    || find_ascii_case_insensitive(prelude, "</style").is_some()
                    || css_fragment_has_unsafe_browser_fallback_token(prelude)
                {
                    continue;
                }

                if prelude.starts_with('@') {
                    let at_name = {
                        let mut p = Parser::new(prelude);
                        match p.next() {
                            Ok(Token::AtKeyword(kw)) => kw.to_ascii_lowercase(),
                            _ => String::new(),
                        }
                    };
                    if at_name == "import" {
                        continue;
                    }
                    let sanitized_body = if matches!(
                        at_name.as_str(),
                        "media"
                            | "supports"
                            | "layer"
                            | "container"
                            | "keyframes"
                            | "-webkit-keyframes"
                    ) {
                        sanitize_browser_fallback_stylesheet(body, depth + 1)
                    } else {
                        sanitize_browser_fallback_declarations(body)
                    };
                    if !sanitized_body.is_empty() {
                        out.push_str(prelude);
                        out.push_str(" { ");
                        out.push_str(&sanitized_body);
                        out.push_str(" }\n");
                    }
                } else {
                    let sanitized_decls = sanitize_browser_fallback_declarations(body);
                    if !sanitized_decls.is_empty() {
                        out.push_str(prelude);
                        out.push_str(" { ");
                        out.push_str(&sanitized_decls);
                        out.push_str(" }\n");
                    }
                }
            }
            _ => i += 1,
        }
    }

    // Defense in depth: never allow `</` to break out of `<style>...</style>`.
    out.replace("</", "<\\/")
}

fn find_matching_brace(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut depth = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            let q = bytes[i];
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// Sanitizes CSS declarations for Browser Fallback (both inline `style="..."` and rule bodies).
///
/// Strips `@import`, `</style>`, `position: fixed`/`sticky`, `behavior`, `-moz-binding`,
/// `expression(...)`, and any `url(...)` whose scheme is not `http`/`https`.
pub(super) fn sanitize_browser_fallback_declarations(raw_decls: &str) -> String {
    let mut safe_decls = Vec::new();

    for decl_slice in split_css_declarations(raw_decls) {
        let decl_trimmed = strip_leading_css_comments(decl_slice);
        if decl_trimmed.is_empty() || decl_trimmed.starts_with('@') {
            continue;
        }
        if find_ascii_case_insensitive(decl_trimmed, "</style").is_some() {
            continue;
        }

        let Some((prop_raw, val_raw)) = decl_trimmed.split_once(':') else {
            continue;
        };
        let Some(prop) = parse_css_ident_lower(prop_raw) else {
            continue;
        };
        let val = val_raw.trim();
        if val.is_empty() {
            continue;
        }
        if matches!(prop.as_str(), "behavior" | "-moz-binding") {
            continue;
        }
        if prop == "position"
            && matches!(
                parse_css_ident_lower(val).as_deref(),
                Some("fixed" | "sticky" | "-webkit-sticky")
            )
        {
            continue;
        }
        if css_fragment_has_unsafe_browser_fallback_token(val) {
            continue;
        }

        safe_decls.push(format!("{prop}: {val}"));
    }

    safe_decls.join("; ")
}

/// Returns `true` if a CSS fragment contains `@import`, `expression(...)`, `BadUrl`, or any
/// `url(...)` whose URL is not a valid `http://` or `https://` URL.
fn css_fragment_has_unsafe_browser_fallback_token(fragment: &str) -> bool {
    let mut parser = Parser::new(fragment);
    scan_browser_fallback_css_tokens(&mut parser, 0)
}

fn scan_browser_fallback_css_tokens(parser: &mut Parser<'_>, depth: usize) -> bool {
    if depth > MAX_CSS_DEPTH {
        return true;
    }
    while let Ok(token) = parser.next_including_whitespace() {
        match token {
            Token::UnquotedUrl(u) => {
                if extract_remote_http_url(u.as_ref()).is_none() {
                    return true;
                }
            }
            Token::BadUrl(_) => return true,
            Token::AtKeyword(kw) if kw.eq_ignore_ascii_case("import") => return true,
            Token::Function(name) => {
                if name.eq_ignore_ascii_case("expression") {
                    return true;
                }
                if name.eq_ignore_ascii_case("url") {
                    let mut valid_http_url = false;
                    let mut unsafe_inside = false;
                    let _ = parser.parse_nested_block(|nested| {
                        while let Ok(inner) = nested.next() {
                            match inner {
                                Token::QuotedString(s) | Token::UnquotedUrl(s) => {
                                    if extract_remote_http_url(s.as_ref()).is_some() {
                                        valid_http_url = true;
                                    } else {
                                        unsafe_inside = true;
                                    }
                                }
                                Token::BadUrl(_) | Token::BadString(_) => {
                                    unsafe_inside = true;
                                }
                                _ => {}
                            }
                        }
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    if unsafe_inside || !valid_http_url {
                        return true;
                    }
                } else if name.eq_ignore_ascii_case("image-set")
                    || name.eq_ignore_ascii_case("-webkit-image-set")
                {
                    let mut unsafe_nested = false;
                    let _ = parser.parse_nested_block(|nested| {
                        if scan_browser_fallback_image_set_tokens(nested, depth + 1) {
                            unsafe_nested = true;
                        }
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    if unsafe_nested {
                        return true;
                    }
                } else {
                    let mut unsafe_nested = false;
                    let _ = parser.parse_nested_block(|nested| {
                        if scan_browser_fallback_css_tokens(nested, depth + 1) {
                            unsafe_nested = true;
                        }
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    if unsafe_nested {
                        return true;
                    }
                }
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                let mut unsafe_nested = false;
                let _ = parser.parse_nested_block(|nested| {
                    if scan_browser_fallback_css_tokens(nested, depth + 1) {
                        unsafe_nested = true;
                    }
                    Ok::<_, cssparser::ParseError<()>>(())
                });
                if unsafe_nested {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Scans the argument list of `image-set(...)` / `-webkit-image-set(...)`, where bare quoted
/// strings are treated as image URLs by CSS Images Level 4 and must be `http://` or `https://`.
fn scan_browser_fallback_image_set_tokens(parser: &mut Parser<'_>, depth: usize) -> bool {
    if depth > MAX_CSS_DEPTH {
        return true;
    }
    while let Ok(token) = parser.next_including_whitespace() {
        match token {
            Token::QuotedString(s) | Token::UnquotedUrl(s) => {
                if extract_remote_http_url(s.as_ref()).is_none() {
                    return true;
                }
            }
            Token::BadUrl(_) | Token::BadString(_) => return true,
            Token::AtKeyword(kw) if kw.eq_ignore_ascii_case("import") => return true,
            Token::Function(name) => {
                if name.eq_ignore_ascii_case("expression") {
                    return true;
                }
                if name.eq_ignore_ascii_case("url") {
                    let mut valid_http_url = false;
                    let mut unsafe_inside = false;
                    let _ = parser.parse_nested_block(|nested| {
                        while let Ok(inner) = nested.next() {
                            match inner {
                                Token::QuotedString(s) | Token::UnquotedUrl(s) => {
                                    if extract_remote_http_url(s.as_ref()).is_some() {
                                        valid_http_url = true;
                                    } else {
                                        unsafe_inside = true;
                                    }
                                }
                                Token::BadUrl(_) | Token::BadString(_) => {
                                    unsafe_inside = true;
                                }
                                _ => {}
                            }
                        }
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    if unsafe_inside || !valid_http_url {
                        return true;
                    }
                } else {
                    let mut unsafe_nested = false;
                    let _ = parser.parse_nested_block(|nested| {
                        if scan_browser_fallback_css_tokens(nested, depth + 1) {
                            unsafe_nested = true;
                        }
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    if unsafe_nested {
                        return true;
                    }
                }
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                let mut unsafe_nested = false;
                let _ = parser.parse_nested_block(|nested| {
                    if scan_browser_fallback_css_tokens(nested, depth + 1) {
                        unsafe_nested = true;
                    }
                    Ok::<_, cssparser::ParseError<()>>(())
                });
                if unsafe_nested {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}
