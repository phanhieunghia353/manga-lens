//! Windows: each worker runs in its own job object with `KILL_ON_JOB_CLOSE`.
//! The job handle belongs to this process, so if the app exits or crashes the
//! handle closes and Windows ends the worker with every process it started
//! (venv launchers, helper processes), with no PID guessing.
//! `CREATE_NO_WINDOW`: the app is a GUI program; workers are console programs.

use process_wrap::tokio::{CommandWrap, CreationFlags, JobObject, KillOnDrop};
use tokio::process::Command;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

pub(super) fn wrap(command: Command) -> CommandWrap {
    let mut wrap = CommandWrap::from(command);
    wrap.wrap(CreationFlags(CREATE_NO_WINDOW)).wrap(JobObject).wrap(KillOnDrop);
    wrap
}
