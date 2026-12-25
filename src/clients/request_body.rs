//! Shared wire-level request helpers for reusable and continuation requests.

use serde_json::Value;

/// Append one user instruction to a serialized provider request body,
/// preserving every byte of the existing body before the insertion point.
///
/// # Errors
///
/// Returns a diagnostic when the body is not valid JSON, the backend is
/// unsupported, or the expected messages/input array is missing.
pub fn append_user_message(
    body: &[u8],
    backend: &str,
    instruction: &str,
) -> Result<Vec<u8>, String> {
    append_continuation(body, backend, std::iter::empty(), instruction)
}

/// Append partial assistant messages followed by the recovery instruction.
///
/// # Errors
///
/// Returns the same request validation errors as [`append_user_message`].
pub(super) fn append_continuation<'a>(
    body: &[u8],
    backend: &str,
    partials: impl Iterator<Item = &'a str>,
    instruction: &str,
) -> Result<Vec<u8>, String> {
    let _: Value = serde_json::from_slice(body)
        .map_err(|error| format!("captured request body is not valid JSON: {error}"))?;
    let (key, item, missing) = match backend {
        "chat_completions" => (
            "messages",
            serde_json::json!({
                "role": "user",
                "content": instruction,
            }),
            "captured Chat Completions body has no messages array",
        ),
        "responses" => (
            "input",
            serde_json::json!({
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": instruction,
                }],
            }),
            "captured Responses body has no input array",
        ),
        other => return Err(format!("unsupported captured backend '{other}'")),
    };
    let mut items = Vec::new();
    for text in partials {
        let message = if backend == "responses" {
            serde_json::json!({
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": text, "annotations": []}],
            })
        } else {
            serde_json::json!({"role": "assistant", "content": text})
        };
        serde_json::to_writer(&mut items, &message).map_err(|error| error.to_string())?;
        items.push(b',');
    }
    serde_json::to_writer(&mut items, &item).map_err(|error| error.to_string())?;
    append_array_item(body, key, &items, missing)
}

fn append_array_item(
    body: &[u8],
    key: &str,
    item: &[u8],
    missing: &str,
) -> Result<Vec<u8>, String> {
    let bytes = std::str::from_utf8(body)
        .map_err(|error| error.to_string())?
        .as_bytes();
    let mut index = object_start(bytes, missing)?;
    loop {
        let Some((name, value_start)) = read_member(bytes, index)? else {
            return Err(missing.to_string());
        };
        if name == key {
            return splice_array_item(bytes, value_start, item, missing);
        }
        let Some(next) = next_member(bytes, value_start)? else {
            return Err(missing.to_string());
        };
        index = next;
    }
}

fn object_start(bytes: &[u8], missing: &str) -> Result<usize, String> {
    let index = skip_ws(bytes, 0);
    if bytes.get(index) != Some(&b'{') {
        return Err(missing.to_string());
    }
    Ok(skip_ws(bytes, index + 1))
}

fn read_member(bytes: &[u8], index: usize) -> Result<Option<(String, usize)>, String> {
    if bytes.get(index) == Some(&b'}') {
        return Ok(None);
    }
    let key_end = skip_string(bytes, index)?;
    let name: String =
        serde_json::from_slice(&bytes[index..key_end]).map_err(|error| error.to_string())?;
    let colon = skip_ws(bytes, key_end);
    if bytes.get(colon) != Some(&b':') {
        return Err("request body object is malformed".to_string());
    }
    Ok(Some((name, skip_ws(bytes, colon + 1))))
}

fn next_member(bytes: &[u8], value_start: usize) -> Result<Option<usize>, String> {
    let index = skip_ws(bytes, skip_value(bytes, value_start)?);
    match bytes.get(index) {
        Some(b',') => Ok(Some(skip_ws(bytes, index + 1))),
        Some(b'}') => Ok(None),
        _ => Err("request body object is malformed".to_string()),
    }
}

fn splice_array_item(
    bytes: &[u8],
    start: usize,
    item: &[u8],
    missing: &str,
) -> Result<Vec<u8>, String> {
    if bytes.get(start) != Some(&b'[') {
        return Err(missing.to_string());
    }
    let end = skip_array(bytes, start)?;
    let mut insert = end - 1;
    while insert > start + 1 && bytes[insert - 1].is_ascii_whitespace() {
        insert -= 1;
    }
    let empty = insert == start + 1;
    let mut output = Vec::with_capacity(bytes.len().saturating_add(item.len()).saturating_add(1));
    output.extend_from_slice(&bytes[..insert]);
    if !empty {
        output.push(b',');
    }
    output.extend_from_slice(item);
    output.extend_from_slice(&bytes[insert..]);
    Ok(output)
}

fn skip_ws(bytes: &[u8], mut index: usize) -> usize {
    while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
        index += 1;
    }
    index
}

fn skip_string(bytes: &[u8], start: usize) -> Result<usize, String> {
    if bytes.get(start) != Some(&b'"') {
        return Err("request body string is malformed".to_string());
    }
    let mut index = start + 1;
    while let Some(byte) = bytes.get(index) {
        match byte {
            b'"' => return Ok(index + 1),
            b'\\' => index += 2,
            _ => index += 1,
        }
    }
    Err("request body string is unterminated".to_string())
}

fn skip_array(bytes: &[u8], start: usize) -> Result<usize, String> {
    let mut index = skip_ws(bytes, start + 1);
    if bytes.get(index) == Some(&b']') {
        return Ok(index + 1);
    }
    loop {
        index = skip_value(bytes, index)?;
        index = skip_ws(bytes, index);
        match bytes.get(index) {
            Some(b',') => index = skip_ws(bytes, index + 1),
            Some(b']') => return Ok(index + 1),
            _ => return Err("request body array is malformed".to_string()),
        }
    }
}

fn skip_object(bytes: &[u8], start: usize) -> Result<usize, String> {
    let mut index = skip_ws(bytes, start + 1);
    if bytes.get(index) == Some(&b'}') {
        return Ok(index + 1);
    }
    loop {
        index = skip_string(bytes, index)?;
        index = skip_ws(bytes, index);
        if bytes.get(index) != Some(&b':') {
            return Err("request body object is malformed".to_string());
        }
        index = skip_value(bytes, skip_ws(bytes, index + 1))?;
        index = skip_ws(bytes, index);
        match bytes.get(index) {
            Some(b',') => index = skip_ws(bytes, index + 1),
            Some(b'}') => return Ok(index + 1),
            _ => return Err("request body object is malformed".to_string()),
        }
    }
}

fn skip_value(bytes: &[u8], start: usize) -> Result<usize, String> {
    match bytes.get(start) {
        Some(b'"') => skip_string(bytes, start),
        Some(b'[') => skip_array(bytes, start),
        Some(b'{') => skip_object(bytes, start),
        Some(b't') => skip_literal(bytes, start, b"true"),
        Some(b'f') => skip_literal(bytes, start, b"false"),
        Some(b'n') => skip_literal(bytes, start, b"null"),
        Some(byte) if byte.is_ascii_digit() || *byte == b'-' => Ok(skip_number(bytes, start)),
        _ => Err("request body value is malformed".to_string()),
    }
}

fn skip_literal(bytes: &[u8], start: usize, literal: &[u8]) -> Result<usize, String> {
    if bytes.get(start..start.saturating_add(literal.len())) == Some(literal) {
        Ok(start + literal.len())
    } else {
        Err("request body value is malformed".to_string())
    }
}

fn skip_number(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 1;
    while bytes.get(index).is_some_and(|next| {
        next.is_ascii_digit() || matches!(next, b'.' | b'e' | b'E' | b'+' | b'-')
    }) {
        index += 1;
    }
    index
}
