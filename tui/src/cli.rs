//! Command-line arguments: where the database and config live, and whether
//! to run the TUI or the MCP server.

use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Tui,
    /// Serve the task database to AI agents over stdio (`stask mcp`).
    Mcp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub mode: Mode,
    pub db: Option<PathBuf>,
    pub config: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("{0} needs a value")]
    MissingValue(String),
    #[error("{0} is given more than once")]
    Repeated(String),
    #[error("unknown argument `{0}` (usage: stask [mcp] [--db PATH] [--config PATH])")]
    Unknown(String),
}

/// Parses the arguments after the program name. Flags and their values may
/// come before or after `mcp`.
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Args, Error> {
    let mut parsed = Args {
        mode: Mode::Tui,
        db: None,
        config: None,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let slot = match arg.as_str() {
            "--db" => &mut parsed.db,
            "--config" => &mut parsed.config,
            "mcp" if parsed.mode == Mode::Tui => {
                parsed.mode = Mode::Mcp;
                continue;
            }
            _ => return Err(Error::Unknown(arg)),
        };
        if slot.is_some() {
            return Err(Error::Repeated(arg));
        }
        let value = args
            .next()
            .ok_or_else(|| Error::MissingValue(arg.clone()))?;
        *slot = Some(PathBuf::from(value));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_strs(args: &[&str]) -> Result<Args, Error> {
        parse(args.iter().map(|arg| arg.to_string()))
    }

    // Tests that `mcp` is found after the flags.
    // Given: the arguments `--db x mcp`
    // When: they are parsed
    // Then: the mode is Mcp and the database path is x
    #[test]
    fn mcp_after_flags_selects_the_server() {
        let args = parse_strs(&["--db", "x", "mcp"]).unwrap();

        assert_eq!(args.mode, Mode::Mcp);
        assert_eq!(args.db, Some(PathBuf::from("x")));
    }

    // Tests that `mcp` is found before the flags.
    // Given: the arguments `mcp --db x --config c`
    // When: they are parsed
    // Then: the mode is Mcp with both paths set
    #[test]
    fn mcp_before_flags_selects_the_server() {
        let args = parse_strs(&["mcp", "--db", "x", "--config", "c"]).unwrap();

        assert_eq!(
            args,
            Args {
                mode: Mode::Mcp,
                db: Some(PathBuf::from("x")),
                config: Some(PathBuf::from("c")),
            }
        );
    }

    // Tests the default.
    // Given: no arguments
    // When: they are parsed
    // Then: the mode is Tui with no paths
    #[test]
    fn no_arguments_start_the_tui() {
        assert_eq!(
            parse_strs(&[]).unwrap(),
            Args {
                mode: Mode::Tui,
                db: None,
                config: None,
            }
        );
    }

    // Tests that a flag's value is never taken for the subcommand.
    // Given: the arguments `--db mcp`
    // When: they are parsed
    // Then: the mode is Tui and the database path is "mcp"
    #[test]
    fn flag_value_named_mcp_is_a_path() {
        let args = parse_strs(&["--db", "mcp"]).unwrap();

        assert_eq!(args.mode, Mode::Tui);
        assert_eq!(args.db, Some(PathBuf::from("mcp")));
    }

    // Tests that typos are reported instead of silently starting the TUI.
    // Given: an unknown word, an unknown flag, a flag missing its value,
    //        and a flag given twice
    // When: each is parsed
    // Then: each is an error naming the problem
    #[test]
    fn unknown_or_incomplete_arguments_are_errors() {
        assert_eq!(parse_strs(&["foo"]), Err(Error::Unknown("foo".to_string())));
        assert_eq!(
            parse_strs(&["--verbose"]),
            Err(Error::Unknown("--verbose".to_string()))
        );
        assert_eq!(
            parse_strs(&["mcp", "mcp"]),
            Err(Error::Unknown("mcp".to_string()))
        );
        assert_eq!(
            parse_strs(&["--db"]),
            Err(Error::MissingValue("--db".to_string()))
        );
        assert_eq!(
            parse_strs(&["--db", "a", "--db", "b"]),
            Err(Error::Repeated("--db".to_string()))
        );
    }
}
