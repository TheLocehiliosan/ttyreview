use std::path::Path;
use std::process::{Command, ExitStatus};

use anyhow::{bail, Context, Result};

/// Expand `{file}` in the argv template and run the external ttyrec viewer.
/// Caller should suspend/restore the TUI around this.
///
/// Ctrl-C while the viewer runs should stop the viewer and return here, not
/// kill ttyreview. On Unix we ignore SIGINT/SIGQUIT in the parent and reset
/// them to default in the child so only the viewer receives the interrupt.
pub fn run_viewer(viewer_cmd: &[String], file: &Path) -> Result<()> {
    let file_str = file.to_string_lossy();
    let argv: Vec<String> = viewer_cmd
        .iter()
        .map(|a| a.replace("{file}", file_str.as_ref()))
        .collect();
    if argv.is_empty() {
        bail!("empty viewer command");
    }

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Child must not inherit parent's temporary SIG_IGN.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGQUIT, libc::SIG_DFL);
                Ok(())
            });
        }
    }

    #[cfg(unix)]
    let _guard = IgnoreInterruptSignals::enter();

    let status = cmd
        .status()
        .with_context(|| format!("spawning viewer `{}`", argv[0]))?;

    if status.success() || viewer_interrupted(&status) {
        return Ok(());
    }
    bail!("viewer exited with {status}");
}

fn viewer_interrupted(status: &ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if matches!(status.signal(), Some(libc::SIGINT | libc::SIGQUIT | libc::SIGTERM)) {
            return true;
        }
    }
    // Common when a process catches SIGINT and exits with 128+signal.
    matches!(status.code(), Some(130 | 131 | 143))
}

/// Ignore SIGINT/SIGQUIT in this process for the duration of a viewer wait.
#[cfg(unix)]
struct IgnoreInterruptSignals;

#[cfg(unix)]
impl IgnoreInterruptSignals {
    fn enter() -> Self {
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
            libc::signal(libc::SIGQUIT, libc::SIG_IGN);
        }
        Self
    }
}

#[cfg(unix)]
impl Drop for IgnoreInterruptSignals {
    fn drop(&mut self) {
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
        }
    }
}
