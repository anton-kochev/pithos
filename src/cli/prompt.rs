//! Yes/no prompts on stdin.

use pithos::output::{Style, narrate};

/// Pure: lowercase, trim, accept `y` or `yes` only. Treats CRLF and trailing
/// whitespace as ignorable. Empty string → false (used by the EOF path in
/// `prompt_confirm`, so piped/CI input without a tty defaults to "no").
fn parse_confirm_answer(line: &str) -> bool {
    let trimmed = line.trim().to_ascii_lowercase();
    trimmed == "y" || trimmed == "yes"
}

/// Narrate the prompt to stderr (newline-terminated, matching house style),
/// read one line from stdin, classify with `parse_confirm_answer`. EOF maps
/// to false — safer default for piped/non-interactive use.
pub(crate) fn prompt_confirm(prompt_msg: &str, style: Style) -> bool {
    narrate(style, "»", prompt_msg);
    let mut buf = String::new();
    match std::io::stdin().read_line(&mut buf) {
        Ok(0) => false,
        Ok(_) => parse_confirm_answer(&buf),
        Err(_) => false,
    }
}

/// Pure: lowercase, trim, accept anything except `n`/`no` as yes.
/// Empty/whitespace-only → yes. Mirrors `parse_confirm_answer` but flips
/// the default for the `.pithos` create-on-missing prompt where Enter
/// should accept the offered minimal stub.
fn parse_confirm_answer_default_yes(line: &str) -> bool {
    let trimmed = line.trim().to_ascii_lowercase();
    !(trimmed == "n" || trimmed == "no")
}

/// Like `prompt_confirm` but yes-default for typed input. EOF still maps
/// to false so non-interactive callers (closed stdin under `assert_cmd`,
/// CI without redirect) don't silently mutate the filesystem.
pub(crate) fn prompt_confirm_default_yes(prompt_msg: &str, style: Style) -> bool {
    narrate(style, "»", prompt_msg);
    let mut buf = String::new();
    match std::io::stdin().read_line(&mut buf) {
        Ok(0) => false,
        Ok(_) => parse_confirm_answer_default_yes(&buf),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_confirm_answer_accepts_y_lowercase() {
        assert!(parse_confirm_answer("y"));
        assert!(parse_confirm_answer("y\n"));
    }

    #[test]
    fn parse_confirm_answer_accepts_yes_lowercase() {
        assert!(parse_confirm_answer("yes"));
        assert!(parse_confirm_answer("yes\n"));
    }

    #[test]
    fn parse_confirm_answer_accepts_mixed_case_yes() {
        assert!(parse_confirm_answer("Y"));
        assert!(parse_confirm_answer("YES"));
        assert!(parse_confirm_answer("Yes"));
        assert!(parse_confirm_answer("YeS"));
    }

    #[test]
    fn parse_confirm_answer_treats_crlf_like_lf() {
        assert!(parse_confirm_answer("y\r\n"));
        assert!(parse_confirm_answer("yes\r\n"));
    }

    #[test]
    fn parse_confirm_answer_rejects_n_no_empty_garbage() {
        assert!(!parse_confirm_answer("n"));
        assert!(!parse_confirm_answer("no"));
        assert!(!parse_confirm_answer("garbage"));
    }

    #[test]
    fn parse_confirm_answer_rejects_whitespace_only() {
        assert!(!parse_confirm_answer("   "));
        assert!(!parse_confirm_answer("\t\n"));
    }

    #[test]
    fn parse_confirm_answer_rejects_yep_and_other_near_matches() {
        assert!(!parse_confirm_answer("yep"));
        assert!(!parse_confirm_answer("yeah"));
        assert!(!parse_confirm_answer("ya"));
    }

    #[test]
    fn parse_confirm_answer_rejects_empty_string() {
        // Locks the EOF→false invariant via the pure path. `prompt_confirm`'s
        // Ok(0) branch returns false directly, but if a future refactor pipes
        // the empty string through `parse_confirm_answer`, the answer stays no.
        assert!(!parse_confirm_answer(""));
    }

    #[test]
    fn parse_confirm_answer_default_yes_accepts_empty() {
        // Empty line / Enter without typing → yes (default-accept).
        assert!(parse_confirm_answer_default_yes(""));
        assert!(parse_confirm_answer_default_yes("\n"));
        assert!(parse_confirm_answer_default_yes("\r\n"));
    }

    #[test]
    fn parse_confirm_answer_default_yes_accepts_whitespace_only() {
        assert!(parse_confirm_answer_default_yes("   "));
        assert!(parse_confirm_answer_default_yes("\t\n"));
    }

    #[test]
    fn parse_confirm_answer_default_yes_accepts_y_yes_mixed_case() {
        assert!(parse_confirm_answer_default_yes("y"));
        assert!(parse_confirm_answer_default_yes("Y"));
        assert!(parse_confirm_answer_default_yes("yes"));
        assert!(parse_confirm_answer_default_yes("YES"));
        assert!(parse_confirm_answer_default_yes("Yes\n"));
    }

    #[test]
    fn parse_confirm_answer_default_yes_rejects_n_and_no() {
        assert!(!parse_confirm_answer_default_yes("n"));
        assert!(!parse_confirm_answer_default_yes("N"));
        assert!(!parse_confirm_answer_default_yes("no"));
        assert!(!parse_confirm_answer_default_yes("NO"));
        assert!(!parse_confirm_answer_default_yes("no\n"));
        assert!(!parse_confirm_answer_default_yes("No\r\n"));
    }

    #[test]
    fn parse_confirm_answer_default_yes_accepts_garbage_as_yes() {
        // Non-`n`/`no` typed input is treated as accept — symmetric with the
        // default-no parser's rule that anything not `y`/`yes` is reject.
        assert!(parse_confirm_answer_default_yes("garbage"));
        assert!(parse_confirm_answer_default_yes("yep"));
        assert!(parse_confirm_answer_default_yes("nope"));
    }
}
