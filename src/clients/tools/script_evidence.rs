//! Limited literal reference discovery, never shell interpretation.
//! Recognized references must be collected successfully or Bash fails closed.

use std::io::Read;
use std::path::Path;

use crate::clients::tools::{ToolContext, file_access, validate_path_in_cwd};
use crate::gates::protocol::ScriptEvidence;

const MAX_SCRIPT_BYTES: u64 = 32 * 1024;

pub(super) fn collect(
    context: &ToolContext,
    command: &str,
) -> Result<Option<ScriptEvidence>, String> {
    let Some(reference) = script_reference(command) else {
        return Ok(None);
    };
    let candidate = context.cwd.join(&reference);
    let candidate = candidate.to_str().ok_or("script path is not UTF-8")?;
    let path = validate_path_in_cwd(context, candidate)?;
    let path_text = path
        .to_str()
        .ok_or("canonical script path is not UTF-8")?
        .to_owned();
    let contents = read_bounded(&path)
        .map_err(|detail| format!("script {}: {detail}", serde_json::json!(reference)))?;
    Ok(Some(ScriptEvidence {
        path: path_text,
        contents,
    }))
}

fn read_bounded(path: &Path) -> Result<String, String> {
    let file = file_access::open_regular_file(path)
        .map_err(|error| format!("script could not be opened: {error}"))?;
    if file.metadata.len() > MAX_SCRIPT_BYTES {
        return Err(format!(
            "script must be a regular file of at most {MAX_SCRIPT_BYTES} bytes"
        ));
    }
    let mut bytes = Vec::new();
    let reader = &file.file;
    reader
        .take(MAX_SCRIPT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("script could not be read: {error}"))?;
    if bytes.len() as u64 > MAX_SCRIPT_BYTES || bytes.contains(&0) {
        return Err(format!(
            "script exceeds {MAX_SCRIPT_BYTES} bytes or contains binary data"
        ));
    }
    String::from_utf8(bytes)
        .map_err(|error| format!("script must contain UTF-8 text: {}", error.utf8_error()))
}

fn script_reference(command: &str) -> Option<String> {
    let words = literal_words(command)?;
    let interpreter = words.first()?.as_str();
    let interpreter = interpreter
        .strip_prefix("/bin/")
        .or_else(|| interpreter.strip_prefix("/usr/bin/"))
        .unwrap_or(interpreter);
    if !matches!(
        interpreter,
        "bash" | "sh" | "zsh" | "dash" | "ksh" | "ksh93" | "ash" | "mksh" | "pdksh"
    ) {
        return None;
    }
    let index = if words.get(1)? == "--" { 2 } else { 1 };
    let path = words.get(index)?;
    if path.is_empty() || path.starts_with(['-', '+']) {
        return None;
    }
    Some(path.clone())
}

/// Only plain literal words and whole single/double-quoted words. Reject shell
/// operators/expansions even in quotes rather than guessing execution semantics.
fn literal_words(command: &str) -> Option<Vec<String>> {
    if command.contains([
        '$', '`', '\\', '\n', '\r', ';', '|', '&', '<', '>', '(', ')', '{', '}', '*', '?', '[',
        ']', '~', '#', '\0',
    ]) {
        return None;
    }
    let mut chars = command.chars().peekable();
    let mut words = Vec::new();
    while let Some(first) = chars.next() {
        if matches!(first, ' ' | '\t') {
            continue;
        }
        words.push(literal_word(first, &mut chars)?);
    }
    Some(words)
}

fn literal_word(
    first: char,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Option<String> {
    let mut word = String::new();
    if matches!(first, '\'' | '"') {
        loop {
            let ch = chars.next()?;
            if ch == first {
                break;
            }
            word.push(ch);
        }
        if chars.peek().is_some_and(|ch| !matches!(ch, ' ' | '\t')) {
            return None;
        }
    } else {
        word.push(first);
        while chars.peek().is_some_and(|ch| !matches!(ch, ' ' | '\t')) {
            let ch = chars.next()?;
            if matches!(ch, '\'' | '"') {
                return None;
            }
            word.push(ch);
        }
    }
    Some(word)
}
