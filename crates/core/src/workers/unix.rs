//! Unix: each worker leads its own process group, killed as a whole on stop or
//! drop. Unlike a Windows job object this does not survive a crash of the app;
//! a parent-death signal is added when a Unix bundle is built.

use process_wrap::tokio::{CommandWrap, KillOnDrop, ProcessGroup};
use tokio::process::Command;

pub(super) fn wrap(command: Command) -> CommandWrap {
    let mut wrap = CommandWrap::from(command);
    wrap.wrap(ProcessGroup::leader()).wrap(KillOnDrop);
    wrap
}
