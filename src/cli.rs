use std::path::PathBuf;

use clap::builder::Resettable;
use clap::{CommandFactory, FromArgMatches, Parser};

use crate::version::VERSION;

/// Tool to monitor if the network connection is up.
#[derive(Debug, Parser)]
#[command(name = "upd", version = VERSION)]
pub struct Cli {
    /// The TOML configuration file to use.
    #[arg(
        short,
        long,
        value_name = "FILE",
        env = "UPD_CONFIG",
        help = "Use the specified TOML configuration file [default: the first that exists of \
                ./.upd.toml, $XDG_CONFIG_HOME/upd/upd.toml, $XDG_CONFIG_DIRS/upd/upd.toml and \
                /etc/upd/upd.toml]"
    )]
    pub config: Option<PathBuf>,

    /// Display debugging output in the console.
    #[arg(short, long)]
    pub debug: bool,
}

impl Cli {
    /// Parses the command line, or exits with a message. An empty `UPD_CONFIG` counts as unset.
    #[must_use]
    pub fn from_command_line() -> Self {
        let command = Self::command().mut_arg("config", |arg| {
            if std::env::var_os("UPD_CONFIG").is_some_and(|value| value.is_empty()) {
                arg.env(Resettable::Reset)
            } else {
                arg
            }
        });
        Self::from_arg_matches(&command.get_matches()).unwrap_or_else(|err| err.exit())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn the_config_file_is_optional() {
        let cli = Cli::try_parse_from(["upd"]).unwrap();

        assert_eq!(cli.config, None);
        assert!(!cli.debug);
    }

    #[test]
    fn accepts_short_and_long_options() {
        let short = Cli::try_parse_from(["upd", "-c", "a.toml", "-d"]).unwrap();
        let long = Cli::try_parse_from(["upd", "--config", "a.toml", "--debug"]).unwrap();

        assert_eq!(short.config, Some(PathBuf::from("a.toml")));
        assert!(short.debug);
        assert_eq!(long.config, short.config);
    }

    #[test]
    fn both_version_spellings_print_the_version() {
        for flag in ["-V", "--version"] {
            let err = Cli::try_parse_from(["upd", flag]).unwrap_err();

            assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
            assert!(err.to_string().contains(VERSION));
        }
    }

    #[test]
    fn unknown_options_are_errors() {
        assert!(Cli::try_parse_from(["upd", "--nope"]).is_err());
    }
}
