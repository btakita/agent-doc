//! Recognition of backtick and tilde fence lines in an existing Markdown scan.

/// Return the delimiter and run length of a possible opener in a trimmed line.
pub fn fence_open(trimmed: &str) -> Option<(char, usize)> {
    let delimiter = trimmed.chars().next()?;
    if delimiter != '`' && delimiter != '~' {
        return None;
    }
    let length = trimmed.chars().take_while(|&ch| ch == delimiter).count();
    (length >= 3).then_some((delimiter, length))
}

/// A closer must use the same delimiter, meet the opener length, and end the line.
pub fn fence_close(trimmed: &str, delimiter: char, opening_length: usize) -> bool {
    if !trimmed.starts_with(delimiter) {
        return false;
    }
    let length = trimmed.chars().take_while(|&ch| ch == delimiter).count();
    length >= opening_length && trimmed[length..].trim().is_empty()
}
