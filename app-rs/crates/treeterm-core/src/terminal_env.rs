//! The environment a terminal's programs see: TreeTerm's terminal, not the one the app (and
//! so the daemon it starts) was launched from.

use std::collections::HashMap;

/// What every PTY's environment says of its terminal, under `env` (which a caller sets on
/// purpose). Also over ssh, where `COLORTERM` is not passed on and programs would fall back
/// to 256 colours.
pub fn with_terminal_identity(env: HashMap<String, String>) -> HashMap<String, String> {
    let identity = [
        ("COLORTERM", "truecolor"),
        ("TERM_PROGRAM", "treeterm"),
        ("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION")),
    ];
    let mut all: HashMap<String, String> =
        identity.into_iter().map(|(key, value)| (key.to_owned(), value.to_owned())).collect();
    all.extend(env);
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_callers_variables_win_over_the_terminals_own() {
        let env = with_terminal_identity(HashMap::from([
            ("COLORTERM".to_owned(), "no".to_owned()),
            ("OTHER".to_owned(), "1".to_owned()),
        ]));
        assert_eq!(env["COLORTERM"], "no");
        assert_eq!(env["OTHER"], "1");
        assert_eq!(env["TERM_PROGRAM"], "treeterm");
        assert_eq!(env["TERM_PROGRAM_VERSION"], env!("CARGO_PKG_VERSION"));
    }
}
