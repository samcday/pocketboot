use std::{fmt::Display, io};

use crate::{
    config::Settings,
    fastboot::{Command, CommandContext, CommandResult},
};

const BOOT_ON_CHARGER: &str = "oem boot-on-charger";
const BOOT_ON_CHARGER_PREFIX: &str = "oem boot-on-charger ";

pub(super) fn commands(settings: Settings) -> Vec<Command> {
    let reader = settings.clone();
    vec![
        Command::exact(
            BOOT_ON_CHARGER,
            move |context: &mut CommandContext<'_>, _command: &str| {
                let on = reader
                    .boot_on_charger()
                    .map_err(|err| failed("read the setting", err))?;
                context.info(if on { "on" } else { "off" })?;
                context.okay(b"")?;
                Ok(CommandResult::continue_())
            },
        ),
        Command::prefix(
            BOOT_ON_CHARGER_PREFIX,
            move |context: &mut CommandContext<'_>, command: &str| {
                let on = parse_switch(command)?;
                settings
                    .set_boot_on_charger(on)
                    .map_err(|err| failed("save the setting", err))?;
                context.okay(b"")?;
                Ok(CommandResult::continue_())
            },
        ),
    ]
}

fn parse_switch(command: &str) -> io::Result<bool> {
    match command.strip_prefix(BOOT_ON_CHARGER_PREFIX).map(str::trim) {
        Some("on") => Ok(true),
        Some("off") => Ok(false),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "use boot-on-charger on or off",
        )),
    }
}

/// Drops the error code: the server takes some, like EIO, for a USB disconnect.
fn failed(action: &str, err: impl Display) -> io::Error {
    io::Error::other(format!("{action}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_switch() {
        assert!(parse_switch("oem boot-on-charger on").unwrap());
        assert!(!parse_switch("oem boot-on-charger off").unwrap());
        assert!(parse_switch("oem boot-on-charger maybe").is_err());
    }
}
