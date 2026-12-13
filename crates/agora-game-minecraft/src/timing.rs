//! Launch-timing diagnostics.
//!
//! These lines answer "where did the 40 seconds go?" while a launch is being tuned, and they are
//! worthless to a player reading ordinary command output: a plain `agora launch` used to print
//! `[launch-timing] resolve: durable plan cache miss, running standard resolver` and a dozen like it
//! between its real messages. They now appear only when asked for, with `agora launch --timings`
//! (which sets [`ENV`]) or by exporting that variable yourself.
//!
//! There is no process-wide cache of the answer on purpose: it is read per line, so a caller that
//! flips the switch mid-process is obeyed, and nothing has to be allowed as process-wide state.

/// Set this to any value to print `[launch-timing]` lines to stderr.
pub const ENV: &str = "AGORA_LAUNCH_TIMING";

/// Whether launch timings were asked for.
pub fn enabled() -> bool {
    std::env::var_os(ENV).is_some_and(|value| !value.is_empty() && value != "0")
}

/// The line to print, or `None` when timings were not asked for.
pub fn line(message: std::fmt::Arguments<'_>) -> Option<String> {
    enabled().then(|| format!("[launch-timing] {message}"))
}

/// Print one `[launch-timing]` line, when timings were asked for.
#[macro_export]
macro_rules! launch_timing {
    ($($arg:tt)*) => {
        if let Some(line) = $crate::timing::line(format_args!($($arg)*)) {
            eprintln!("{line}");
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The switch decides whether a line is built at all: an ordinary launch must print nothing,
    /// and `--timings` must still get the line it asked for.
    #[test]
    fn a_timing_line_exists_only_when_asked_for() {
        std::env::remove_var(ENV);
        assert!(!enabled());
        assert_eq!(line(format_args!("resolve: {} ms", 7)), None);

        std::env::set_var(ENV, "1");
        assert!(enabled());
        assert_eq!(
            line(format_args!("resolve: {} ms", 7)).as_deref(),
            Some("[launch-timing] resolve: 7 ms")
        );

        // An exported-but-empty value is a shell that half-set it, not a request.
        std::env::set_var(ENV, "");
        assert!(!enabled());
        std::env::remove_var(ENV);
    }
}
