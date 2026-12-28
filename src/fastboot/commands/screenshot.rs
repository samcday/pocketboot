use std::io;

use crate::{
    fastboot::{Command, CommandContext, CommandResult},
    screenshot::Requester,
};

pub(super) fn command(requester: Option<Requester>) -> Command {
    Command::exact(
        "oem screenshot",
        move |context: &mut CommandContext<'_>, _command: &str| handle(context, requester.as_ref()),
    )
}

fn handle(
    context: &mut CommandContext<'_>,
    requester: Option<&Requester>,
) -> io::Result<CommandResult> {
    context.clear_staged();
    let screenshot = requester
        .ok_or_else(|| io::Error::other("the UI is not running"))?
        .take()?;
    let png = screenshot.to_png()?;
    context.info(format!(
        "{}x{} screenshot staged ({} bytes)",
        screenshot.width,
        screenshot.height,
        png.len()
    ))?;
    context.stage("screenshot", png);
    context.info("run `fastboot get_staged screenshot.png`")?;
    context.okay(b"")?;
    Ok(CommandResult::continue_())
}
