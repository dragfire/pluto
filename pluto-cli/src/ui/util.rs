/// Strip ANSI escape codes from a string
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ansi = false;
    for c in s.chars() {
        if in_ansi {
            if c.is_ascii_alphabetic() {
                in_ansi = false;
            }
        } else if c == '\x1b' {
            in_ansi = true;
        } else {
            out.push(c);
        }
    }
    out
}

/// Calculate how many terminal rows a string will occupy
pub fn count_rendered_lines(text: &str, width: u16) -> u16 {
    let text = strip_ansi(text);
    let clean = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(&text);
    if clean.is_empty() {
        return 1;
    }
    let mut count = 0u16;
    for line in clean.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let chars = line.chars().count() as u16;
        if chars == 0 {
            count += 1;
        } else {
            count += ((chars - 1) / width) + 1;
        }
    }
    count
}

/// Convert a string to raw-mode-safe output (handles line endings)
pub fn to_raw(s: &str) -> String {
    let mut out = s.replace('\n', "\r\n");
    if !out.ends_with("\r\n") {
        out.push_str("\r\n");
    }
    out
}
