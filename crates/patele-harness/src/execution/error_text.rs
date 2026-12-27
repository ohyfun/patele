//! Condense a provider/vendor error message into one short human line.
//!
//! `pi` forwards the upstream provider's raw error as `errorMessage` — often a
//! full JSON object or an HTML error page on top of an HTTP status
//! (`OpenAI API error (429): {"param":null,"code":"rate_limit_exceeded",...}`).
//! Mirroring that verbatim into the chat bubble filled the whole screen. The
//! chat wants the status + the provider's own sentence, nothing else.

/// Hard cap on the condensed line (characters, not bytes).
pub const ERROR_SUMMARY_MAX_CHARS: usize = 240;

/// Turn a raw vendor error string into a concise one-line summary (never
/// empty when the input has any non-whitespace content; unchanged fallback
/// text with no status/JSON is simply whitespace-collapsed + capped).
pub fn condense_vendor_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let (prefix, payload) = split_prefix(trimmed);
    let (provider, mut status) = parse_prefix(prefix);
    let mut message: Option<String> = None;
    let mut error_type: Option<String> = None;

    if let Some(json) = extract_json_object(payload).and_then(|slice| {
        serde_json::from_str::<serde_json::Value>(slice)
            .ok()
            .map(|value| (slice, value))
    }) {
        let (slice, value) = json;
        // Keep text outside the JSON (if any) when the object has no message.
        let _ = slice;
        if let Some(obj) = value.as_object() {
            status = status.or_else(|| status_from_value(&value));
            message = first_string(
                [
                    obj.get("message"),
                    obj.get("error").and_then(|e| e.get("message")),
                    obj.get("error_description"),
                    obj.get("detail"),
                    obj.get("error").filter(|e| e.is_string()),
                ]
                .into_iter()
                .flatten(),
            );
            error_type = obj
                .get("type")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    obj.get("error")
                        .and_then(|e| e.get("type"))
                        .and_then(|v| v.as_str())
                })
                .or_else(|| obj.get("code").and_then(|v| v.as_str()))
                .map(str::to_string);
        } else if let Some(text) = value.as_str() {
            message = Some(text.to_string());
        }
    } else {
        message = Some(strip_markup(payload));
    }

    // Normalize the provider's own message: drop boilerplate wrappers and
    // collapse whitespace.
    let mut message = message
        .map(|text| strip_provider_noise(&collapse_whitespace(&text)))
        .unwrap_or_default();
    if message.is_empty() {
        if let Some(kind) = error_type.filter(|kind| !kind.trim().is_empty()) {
            message = kind;
        }
    }
    let mut out = String::new();
    if let Some(provider) = provider {
        out.push_str(&provider);
        out.push(' ');
    }
    if let Some(code) = status {
        out.push_str(&code.to_string());
        if !message.is_empty() {
            out.push_str(": ");
        }
    } else if !out.is_empty() && !message.is_empty() {
        out.push_str(": ");
    }
    out.push_str(&message);
    let out = out.trim().to_string();
    if out.is_empty() {
        return cap_chars(&collapse_whitespace(trimmed), ERROR_SUMMARY_MAX_CHARS);
    }
    cap_chars(&out, ERROR_SUMMARY_MAX_CHARS)
}

/// Split `"<prefix>: <payload>"` when the payload starts with `{` or `<`
/// (a JSON object / HTML error page). Otherwise the whole text is payload.
fn split_prefix(raw: &str) -> (&str, &str) {
    if let Some(json_start) = raw.find('{') {
        let head = raw[..json_start].trim_end();
        if head.is_empty() || head.ends_with(':') {
            return (head.trim_end_matches(':').trim(), &raw[json_start..]);
        }
    }
    if let Some(html_start) = raw.find('<') {
        let head = raw[..html_start].trim_end();
        if head.is_empty() || head.ends_with(':') {
            return (head.trim_end_matches(':').trim(), &raw[html_start..]);
        }
    }
    ("", raw)
}

/// Parse `"OpenAI API error (429)"` / `"HTTP 429"` / `"status 429"` into
/// `(provider, status)`.
fn parse_prefix(prefix: &str) -> (Option<String>, Option<u16>) {
    let prefix = prefix.trim();
    if prefix.is_empty() {
        return (None, None);
    }
    let status = find_status_code(prefix);
    // Provider label: the leading token(s) before "error"/"HTTP"/status.
    let mut label = prefix.to_string();
    if let Some(idx) = label.to_ascii_lowercase().find(" api error") {
        label.truncate(idx);
    } else if let Some(idx) = label.to_ascii_lowercase().find(" error") {
        label.truncate(idx);
    }
    let label = label
        .trim()
        .trim_end_matches(|c: char| c.is_ascii_digit() || " ():".contains(c))
        .trim();
    let provider = (!label.is_empty()
        && label.len() <= 32
        && !matches!(
            label.to_ascii_lowercase().as_str(),
            "http" | "status" | "error"
        )
        && label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " ._-".contains(c)))
    .then(|| label.to_string());
    (provider, status)
}

fn find_status_code(text: &str) -> Option<u16> {
    let bytes = text.as_bytes();
    let is_code_at = |index: usize| -> Option<u16> {
        if index + 3 > bytes.len() {
            return None;
        }
        if !bytes[index..index + 3].iter().all(u8::is_ascii_digit) {
            return None;
        }
        let code: u16 = std::str::from_utf8(&bytes[index..index + 3])
            .ok()?
            .parse()
            .ok()?;
        (400..=599).contains(&code).then_some(code)
    };
    for index in 0..bytes.len() {
        // Only consider a code preceded by a non-digit boundary.
        if index > 0 && bytes[index - 1].is_ascii_digit() {
            continue;
        }
        if let Some(code) = is_code_at(index) {
            // Must be followed by a non-digit (end, space, ')', ',', ':').
            if index + 3 == bytes.len() || !bytes[index + 3].is_ascii_digit() {
                return Some(code);
            }
        }
    }
    None
}

fn status_from_value(value: &serde_json::Value) -> Option<u16> {
    for key in ["status", "status_code", "statusCode"] {
        if let Some(code) = value.get(key).and_then(|v| v.as_u64()) {
            if (400..=599).contains(&code) {
                return Some(code as u16);
            }
        }
        if let Some(text) = value.get(key).and_then(|v| v.as_str()) {
            if let Ok(code) = text.trim().parse::<u16>() {
                if (400..=599).contains(&code) {
                    return Some(code);
                }
            }
        }
    }
    None
}

fn first_string<'a>(values: impl Iterator<Item = &'a serde_json::Value>) -> Option<String> {
    values
        .filter_map(|value| value.as_str())
        .map(str::trim)
        .find(|text| !text.is_empty())
        .map(str::to_string)
}

fn extract_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (end > start).then(|| &text[start..=end])
}

/// Remove inner boilerplate wrappers providers nest around the real sentence.
fn strip_provider_noise(message: &str) -> String {
    let mut text = message.trim().to_string();
    loop {
        let lower = text.to_ascii_lowercase();
        // "Error from provider (Console): …"
        if let Some(rest) = lower.strip_prefix("error from provider") {
            if let Some(colon) = rest.find(':') {
                let after = &text[text.len() - rest.len() + colon + 1..];
                text = after.trim().to_string();
                continue;
            }
        }
        // "Upstream request failed: [rate_limit_exceeded] …"
        if lower.starts_with("upstream request failed") {
            if let Some(colon) = text.find(':') {
                let mut after = text[colon + 1..].trim().to_string();
                if after.starts_with('[') {
                    if let Some(close) = after.find(']') {
                        after = after[close + 1..].trim().to_string();
                    }
                }
                if !after.is_empty() {
                    text = after;
                    continue;
                }
            }
        }
        break;
    }
    text
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strip HTML tags and decode a handful of common entities.
fn strip_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                if in_tag {
                    in_tag = false;
                    out.push(' ');
                }
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let out = out
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&nbsp;", " ");
    collapse_whitespace(&out)
}

fn cap_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut capped: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    capped.push('…');
    capped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn condenses_a_rate_limit_json_blob_to_one_line() {
        let raw = r#"OpenAI API error (429): {"param":null,"code":"rate_limit_exceeded","type":"rate_limit_error","message":"Error from provider (Console): Upstream request failed: [rate_limit_exceeded] Rate limit exceeded. Please retry after a brief wait."}"#;
        assert_eq!(
            condense_vendor_error(raw),
            "OpenAI 429: Rate limit exceeded. Please retry after a brief wait."
        );
    }

    #[test]
    fn extracts_nested_error_message_and_keeps_short_plain_text() {
        assert_eq!(
            condense_vendor_error(
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
            ),
            "Overloaded"
        );
        assert_eq!(
            condense_vendor_error("Connection error."),
            "Connection error."
        );
    }

    #[test]
    fn strips_html_pages_and_caps_long_text() {
        let html =
            "<!DOCTYPE html><html><body><h1>502 Bad Gateway</h1><p>Cloudflare</p></body></html>";
        let out = condense_vendor_error(html);
        assert!(!out.contains('<'));
        assert!(out.contains("502 Bad Gateway"));
        let long = "x".repeat(1000);
        let out = condense_vendor_error(&long);
        assert_eq!(out.chars().count(), ERROR_SUMMARY_MAX_CHARS);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn json_object_without_message_falls_back_to_code() {
        let out = condense_vendor_error(r#"HTTP 503: {"code":"service_unavailable"}"#);
        assert_eq!(out, "503: service_unavailable");
    }
}
