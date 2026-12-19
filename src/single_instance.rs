//! Single-instance guard. The first launch owns a per-user local endpoint (a
//! named pipe on Windows, a Unix socket elsewhere); a later launch finds it,
//! asks the running instance to show its window, and exits. The endpoint
//! goes away with its process, so a crash never leaves a stale lock.

use tokio::sync::mpsc::{self, UnboundedReceiver};

/// Outcome of [`acquire`].
pub enum Instance {
    /// This process is the only instance. Each message asks it to show its
    /// window because another launch was attempted.
    Primary(UnboundedReceiver<()>),
    /// Another instance is running and was asked to show its window.
    Secondary,
}

/// Claims the single-instance endpoint, or hands off to the running instance.
/// When the endpoint cannot be set up at all, runs as the primary instance
/// rather than refusing to start.
pub fn acquire() -> Instance {
    acquire_endpoint(&user_tag())
}

/// [`acquire`] for the endpoint named after `tag`.
fn acquire_endpoint(tag: &str) -> Instance {
    let (sender, receiver) = mpsc::unbounded_channel();
    match platform::acquire(tag, sender) {
        Ok(true) => Instance::Primary(receiver),
        Ok(false) => Instance::Secondary,
        Err(error) => {
            eprintln!("single instance check failed: {error}");
            Instance::Primary(receiver)
        }
    }
}

/// Distinguishes users on the same machine (named pipes are machine-wide).
/// Characters outside ASCII letters and digits are hex-encoded, so distinct
/// names (including non-ASCII ones) stay distinct.
fn user_tag() -> String {
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_default();
    let tag: String = user
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_string()
            } else {
                format!("_{:x}", u32::from(c))
            }
        })
        .collect();
    if tag.is_empty() {
        "default".into()
    } else {
        tag
    }
}

#[cfg(windows)]
mod platform {
    use std::{io, io::Write as _, time::Duration};

    use tokio::{
        io::AsyncReadExt as _,
        net::windows::named_pipe::{NamedPipeServer, ServerOptions},
        sync::mpsc::UnboundedSender,
    };

    fn pipe_name(tag: &str) -> String {
        format!(r"\\.\pipe\rusker_desktop_instance_{tag}")
    }

    fn server(name: &str, first: bool) -> io::Result<NamedPipeServer> {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create(name)
    }

    /// `Ok(true)`: this process owns the pipe. `Ok(false)`: another instance
    /// owns it and was asked to show its window.
    pub(super) fn acquire(tag: &str, activate: UnboundedSender<()>) -> io::Result<bool> {
        let name = pipe_name(tag);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let first = {
            let _context = runtime.enter();
            server(&name, true)
        };
        match first {
            Ok(first) => {
                std::thread::Builder::new()
                    .name("rusker-instance".into())
                    .spawn(move || runtime.block_on(serve(name, first, activate)))?;
                Ok(true)
            }
            // Creating the first instance of an existing pipe is refused.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                notify(&name);
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    async fn serve(name: String, mut current: NamedPipeServer, activate: UnboundedSender<()>) {
        loop {
            if current.connect().await.is_err() {
                return;
            }
            // Open the next instance before handling this client, so a quick
            // second launch never finds the pipe missing.
            let next = match server(&name, false) {
                Ok(next) => next,
                Err(_) => return,
            };
            let mut client = std::mem::replace(&mut current, next);
            let mut byte = [0u8; 1];
            let _ = tokio::time::timeout(Duration::from_secs(1), client.read(&mut byte)).await;
            if activate.send(()).is_err() {
                return;
            }
        }
    }

    fn notify(name: &str) {
        // Let the running instance take the foreground; Windows only allows
        // that for the process the user just interacted with (this one).
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
                windows_sys::Win32::UI::WindowsAndMessaging::ASFW_ANY,
            );
        }
        // All pipe instances may be momentarily busy; retry briefly.
        for _ in 0..20 {
            match std::fs::OpenOptions::new().write(true).open(name) {
                Ok(mut pipe) => {
                    let _ = pipe.write_all(b"1");
                    return;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::{
        io::{self, Read as _, Write as _},
        os::unix::net::{UnixListener, UnixStream},
        path::PathBuf,
        time::Duration,
    };

    use tokio::sync::mpsc::UnboundedSender;

    fn socket_path(tag: &str) -> PathBuf {
        let directory = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        directory.join(format!("rusker-desktop-{tag}.sock"))
    }

    pub(super) fn acquire(tag: &str, activate: UnboundedSender<()>) -> io::Result<bool> {
        let path = socket_path(tag);
        if let Ok(mut stream) = UnixStream::connect(&path) {
            let _ = stream.write_all(b"1");
            return Ok(false);
        }
        // Nothing answers: a leftover socket file from a crashed instance.
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        std::thread::Builder::new()
            .name("rusker-instance".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let _ = stream.read(&mut [0u8; 1]);
                    if activate.send(()).is_err() {
                        return;
                    }
                }
            })?;
        Ok(true)
    }
}

#[cfg(not(any(windows, unix)))]
mod platform {
    pub(super) fn acquire(
        _: &str,
        _: tokio::sync::mpsc::UnboundedSender<()>,
    ) -> std::io::Result<bool> {
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::{acquire_endpoint, Instance};

    #[test]
    fn user_tag_is_safe_for_pipe_and_file_names() {
        let tag = super::user_tag();
        assert!(!tag.is_empty());
        assert!(tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    }

    #[test]
    fn a_second_launch_activates_the_first_and_backs_off() {
        let tag = format!("test_{}", std::process::id());
        let Instance::Primary(mut requests) = acquire_endpoint(&tag) else {
            panic!("the first launch must own the endpoint");
        };
        for _ in 0..2 {
            assert!(matches!(acquire_endpoint(&tag), Instance::Secondary));
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let request = runtime.block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv()).await
            });
            assert_eq!(request, Ok(Some(())));
        }
    }
}
