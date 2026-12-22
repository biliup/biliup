//! Starting external programs (ffmpeg, streamlink, yt-dlp, hook commands).

use std::ffi::OsStr;

/// Whether the current OS runtime allows spawning external child processes
/// (`posix_spawn` / `execve`). iOS App Sandbox forbids spawning child binaries.
pub const fn can_spawn_subprocesses() -> bool {
    !cfg!(target_os = "ios")
}

/// Without this, a host that has no console (the desktop app is a
/// GUI-subsystem program) gets a new console window for every console program
/// it starts. A host running in a terminal must not use it: its children would
/// get their own hidden console instead of sharing the terminal, so Ctrl+C and
/// their output would no longer reach it.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetConsoleWindow() -> *mut std::ffi::c_void;
}

/// Whether child processes are started with `CREATE_NO_WINDOW`: on Windows when
/// this process has no console window, never elsewhere.
pub fn hides_console_windows() -> bool {
    #[cfg(windows)]
    {
        // SAFETY: takes no arguments and only reads this process's console state.
        unsafe { GetConsoleWindow() }.is_null()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// [`std::process::Command::new`] that opens no console window on Windows when
/// this process has no console of its own.
pub fn std_command(program: impl AsRef<OsStr>) -> std::process::Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut command = std::process::Command::new(program);
    #[cfg(windows)]
    if hides_console_windows() {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// [`tokio::process::Command::new`] that opens no console window on Windows
/// when this process has no console of its own, and terminates the child when
/// the [`tokio::process::Child`] handle is dropped.
pub fn command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    let mut command = tokio::process::Command::from(std_command(program));
    command.kill_on_drop(true);
    command
}

#[cfg(test)]
mod tests {
    use super::command;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn command_kills_spawned_child_on_drop() {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = command("ping");
            c.args(["-n", "30", "127.0.0.1"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = command("sleep");
            c.arg("30");
            c
        };

        cmd.stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = cmd.spawn().expect("spawn test child");
        let mut stdout = child.stdout.take().expect("piped stdout");

        // Dropping `child` must kill the process immediately because `kill_on_drop(true)` is set,
        // closing the child's write end of `stdout` well before the 30s sleep completes.
        drop(child);

        let mut sink = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), stdout.read_to_end(&mut sink))
            .await
            .expect("child process should be terminated on drop and close stdout promptly")
            .expect("read stdout to EOF");
    }
}
