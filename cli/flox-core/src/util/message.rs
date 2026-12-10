use std::fmt::Display;

use crossterm::style::Stylize;

pub fn format_error(v: impl Display) -> String {
    let icon = if stderr_supports_color() {
        "✘".red().to_string()
    } else {
        "✘".to_string()
    };
    format!("{icon} ERROR: {v}")
}

pub fn format_updated(v: impl Display) -> String {
    let icon = if stderr_supports_color() {
        "✔".green().to_string()
    } else {
        "✔".to_string()
    };
    format!("{icon} {v}")
}

/// Render a value that Flox does not control, such as a path, for
/// interpolation into a user-facing message, so that the value cannot change
/// what the terminal displays: control characters and Unicode format
/// characters are written as visible escapes. Quotes, backslashes and the
/// other characters that [`str::escape_debug`] escapes are written as
/// escapes too, which is accepted to avoid keeping a table of the format
/// characters here.
///
/// Escape at interpolation. Once the value is joined to a message, its
/// control characters cannot be told apart from the newlines and color codes
/// that the message adds itself, so no filter at the output can do this.
///
/// `{:?}` and [`char::escape_debug`] are not substitutes: they escape every
/// combining mark, so a decomposed accented name would print as escapes.
/// [`str::escape_debug`] escapes a combining mark only at the start of the
/// value.
pub fn escape_control_chars(v: impl Display) -> String {
    v.to_string().escape_debug().to_string()
}

pub fn stdout_supports_color() -> bool {
    supports_color::on(supports_color::Stream::Stdout).is_some()
}

pub fn stderr_supports_color() -> bool {
    supports_color::on(supports_color::Stream::Stderr).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_control_chars_escapes_control_and_format_characters() {
        assert_eq!(
            escape_control_chars("/a\u{1b}[2K\u{9b}1A\r\n\u{7f}/b\u{202e}c\u{200b}d\u{2028}e"),
            r"/a\u{1b}[2K\u{9b}1A\r\n\u{7f}/b\u{202e}c\u{200b}d\u{2028}e",
        );

        let ordinary = "/home/zoë/my proj/cafe\u{301}/日本語/🚀";
        assert_eq!(escape_control_chars(ordinary), ordinary);
    }
}
