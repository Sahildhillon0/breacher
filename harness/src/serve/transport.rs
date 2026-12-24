//! How a client reaches the background service (D-151, D-184).
//!
//! **Unix:** a socket at `<data dir>/breacher/serve.sock`, in a 0700 directory, the socket 0600:
//! only this user can connect. One service per data directory: an exclusive `flock` on
//! `serve.lock`, which the kernel releases however the service ends.
//!
//! **Windows:** a named pipe. The pipe namespace is shared by every user of the machine, so the
//! pipe's name is random, and the service writes it with a random token to
//! `<data dir>\breacher\serve.pipe`, which only this user can read (the data directory's ACL). A
//! client reads the file, connects, and attaches only to a service whose `Hello` carries the
//! token, so nobody else can pose as the service and read what is typed, even under a name
//! learned by listing pipes while it ran. The pipe refuses remote clients; its default ACL lets
//! other users open it only for reading, and the service says nothing before a client's
//! `Hello`, which needs writing. One service per data directory: `serve.lock` opened with no
//! sharing, which Windows releases however the service ends.

use std::io;
use std::path::{Path, PathBuf};

/// `<data dir>/breacher`, where the socket or pipe file and the lock live.
pub(super) fn dir() -> io::Result<PathBuf> {
    crate::paths::serve_socket().and_then(|socket| socket.parent().map(Path::to_path_buf)).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "the background service needs a data directory (set XDG_DATA_HOME or HOME, or LOCALAPPDATA on Windows)",
        )
    })
}

#[cfg(unix)]
pub(super) use unix::*;
#[cfg(windows)]
pub(super) use windows::*;

#[cfg(unix)]
mod unix {
    use super::*;
    use tokio::net::{UnixListener, UnixStream};

    /// A client's connection.
    pub(crate) type ClientConn = UnixStream;
    /// The service's side of a connection.
    pub(crate) type ServerConn = UnixStream;

    /// Where the service is, as a client finds it.
    pub(crate) struct Address {
        socket: PathBuf,
    }

    impl Address {
        /// What the service's `Hello` must carry; nothing on Unix, where the socket's
        /// directory already keeps everyone else out.
        pub(crate) fn token(&self) -> &str {
            ""
        }
    }

    pub(crate) fn address() -> io::Result<Address> {
        Ok(Address { socket: dir()?.join("serve.sock") })
    }

    pub(crate) async fn connect(address: &Address) -> io::Result<ClientConn> {
        UnixStream::connect(&address.socket).await
    }

    /// The listening socket; removed when dropped.
    pub(crate) struct Listener {
        inner: UnixListener,
        socket: PathBuf,
    }

    /// Listens in `dir`, which the caller has made and locked. A socket a dead service left
    /// behind is replaced.
    pub(crate) fn listen(dir: &Path) -> io::Result<Listener> {
        let socket = dir.join("serve.sock");
        let _ = std::fs::remove_file(&socket);
        let inner = UnixListener::bind(&socket)?;
        set_mode(&socket, 0o600)?;
        Ok(Listener { inner, socket })
    }

    impl Listener {
        pub(crate) async fn accept(&mut self) -> io::Result<ServerConn> {
            self.inner.accept().await.map(|(stream, _)| stream)
        }

        pub(crate) fn token(&self) -> String {
            String::new()
        }

        pub(crate) fn describe(&self) -> String {
            self.socket.display().to_string()
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    /// Makes `dir` this user's only.
    pub(crate) fn make_private(dir: &Path) -> io::Result<()> {
        set_mode(dir, 0o700)
    }

    fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }

    /// The service lock in `dir`, held while the returned file is open; `None` when another
    /// process holds it. The file itself stays: removing it would let a waiting opener lock an
    /// unlinked file.
    pub(crate) fn take_lock(dir: &Path) -> io::Result<Option<std::fs::File>> {
        crate::copy::lock_file(&dir.join("serve.lock"), true)
    }

    /// Detaches `command` from this terminal: a process group of its own, so hanging the
    /// terminal up doesn't end it.
    pub(crate) fn detach(command: &mut std::process::Command) -> io::Result<std::process::Child> {
        use std::os::unix::process::CommandExt;
        command.process_group(0).spawn()
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::time::Duration;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

    /// A client's connection.
    pub(crate) type ClientConn = NamedPipeClient;
    /// The service's side of a connection.
    pub(crate) type ServerConn = NamedPipeServer;

    /// `ERROR_PIPE_BUSY`: every instance is connected; wait for the next.
    const PIPE_BUSY: i32 = 231;
    /// How long a client waits for a free instance.
    const BUSY_WAIT: Duration = Duration::from_secs(2);

    /// What `serve.pipe` holds.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct PipeFile {
        pipe: String,
        token: String,
    }

    /// Where the service is, as a client finds it, and what proves it is this user's.
    pub(crate) struct Address {
        pipe: String,
        token: String,
    }

    impl Address {
        pub(crate) fn token(&self) -> &str {
            &self.token
        }
    }

    fn pipe_file(dir: &Path) -> PathBuf {
        dir.join("serve.pipe")
    }

    /// The running service's address; `NotFound` when none has written it.
    pub(crate) fn address() -> io::Result<Address> {
        let text = std::fs::read_to_string(pipe_file(&dir()?))?;
        let file: PipeFile = serde_json::from_str(&text).map_err(|err| io::Error::new(io::ErrorKind::NotFound, err))?;
        if !file.pipe.starts_with(r"\\.\pipe\breacher-serve-") || file.token.len() < 32 {
            return Err(io::Error::new(io::ErrorKind::NotFound, "serve.pipe doesn't name a Breacher service"));
        }
        Ok(Address { pipe: file.pipe, token: file.token })
    }

    pub(crate) async fn connect(address: &Address) -> io::Result<ClientConn> {
        let started = std::time::Instant::now();
        loop {
            match ClientOptions::new().open(&address.pipe) {
                Err(err) if err.raw_os_error() == Some(PIPE_BUSY) && started.elapsed() < BUSY_WAIT => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                other => return other,
            }
        }
    }

    /// `bytes` random bytes as hex.
    fn random_hex(bytes: usize) -> io::Result<String> {
        let mut buf = vec![0u8; bytes];
        getrandom::getrandom(&mut buf).map_err(|err| io::Error::other(format!("no randomness: {err}")))?;
        Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
    }

    /// The pipe, its next free instance, and the file that names it (removed when dropped).
    pub(crate) struct Listener {
        name: String,
        next: NamedPipeServer,
        file: PathBuf,
        token: String,
    }

    fn instance(name: &str, first: bool) -> io::Result<NamedPipeServer> {
        ServerOptions::new().first_pipe_instance(first).reject_remote_clients(true).create(name)
    }

    /// Creates a pipe under a new random name, refusing one that already exists (so nobody
    /// else's pipe is joined), then writes its name and token for clients.
    pub(crate) fn listen(dir: &Path) -> io::Result<Listener> {
        let name = format!(r"\\.\pipe\breacher-serve-{}", random_hex(16)?);
        let token = random_hex(32)?;
        let next = instance(&name, true)?;
        let file = pipe_file(dir);
        let written =
            serde_json::to_string(&PipeFile { pipe: name.clone(), token: token.clone() }).map_err(io::Error::other)?;
        // Whole or not at all: a client never reads half a file.
        let partial = dir.join("serve.pipe.new");
        std::fs::write(&partial, written)?;
        std::fs::rename(&partial, &file)?;
        Ok(Listener { name, next, file, token })
    }

    impl Listener {
        pub(crate) async fn accept(&mut self) -> io::Result<ServerConn> {
            self.next.connect().await?;
            let fresh = instance(&self.name, false)?;
            Ok(std::mem::replace(&mut self.next, fresh))
        }

        pub(crate) fn token(&self) -> String {
            self.token.clone()
        }

        pub(crate) fn describe(&self) -> String {
            self.name.clone()
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.file);
        }
    }

    /// The data directory under `LOCALAPPDATA` is already this user's only.
    pub(crate) fn make_private(_dir: &Path) -> io::Result<()> {
        Ok(())
    }

    /// The service lock in `dir`: the file open with no sharing, which Windows releases when
    /// the service ends however it ends; `None` when another process has it open.
    pub(crate) fn take_lock(dir: &Path) -> io::Result<Option<std::fs::File>> {
        crate::copy::lock_file(&dir.join("serve.lock"), true)
    }

    /// Detaches `command` from this console: a hidden console of its own, and out of this
    /// terminal's job where the job allows it (a terminal that kills its job on close would end
    /// the service with it). With no console at all, every git or docker the service runs would
    /// open a window of its own. A process group isn't needed, the console being another one, and
    /// would turn ctrl+c off for every program in the service's `ctrl+t` terminal.
    pub(crate) fn detach(command: &mut std::process::Command) -> io::Result<std::process::Child> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        command.creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
        match command.spawn() {
            Ok(child) => Ok(child),
            // The job doesn't allow breaking away: stay in it.
            Err(_) => {
                command.creation_flags(CREATE_NO_WINDOW);
                command.spawn()
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Its children inherit the console it has; one with none gives each a window.
        #[test]
        fn a_detached_service_has_a_console_for_what_it_runs() {
            let dir = std::env::temp_dir().join(format!("breacher-detach-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let mut command = std::process::Command::new("cmd");
            // Opening CONOUT$ fails in a process without a console.
            command.args(["/d", "/c", "(echo.>CONOUT$) && echo yes>has || echo no>has"]).current_dir(&dir);
            command.stdin(std::process::Stdio::null());
            command.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            detach(&mut command).unwrap().wait().unwrap();
            let has = std::fs::read_to_string(dir.join("has")).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert_eq!(has.trim(), "yes");
        }
    }
}
