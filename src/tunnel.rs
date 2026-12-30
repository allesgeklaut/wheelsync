//! SSH port forward using the system `ssh`, which does key handling and host key checks.
use crate::config::Server;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const SOCKET_VAR: &str = "WHEELSYNC_ASKPASS_SOCKET";
const PORT_ATTEMPTS: u32 = 4;

/// How `ssh` may obtain a password.
pub enum Auth {
    /// `ssh` prompts on the terminal itself; this program never sees the password.
    Terminal,
    /// No prompting at all: SSH keys or agent only (used by the TUI's first attempt).
    KeyOnly,
    /// Hand over this password through `SSH_ASKPASS` (see `askpass_main`).
    Password(String),
}

#[derive(Debug)]
pub enum TunnelError {
    /// Key or password refused.
    AuthFailed,
    /// Host key unknown or changed. Never accepted automatically; the text says what to do.
    HostKey(String),
    Other(String),
}

impl fmt::Display for TunnelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AuthFailed => f.write_str("SSH login failed: the key or password was refused"),
            Self::HostKey(text) => f.write_str(text),
            Self::Other(text) => write!(f, "SSH tunnel failed: {text}"),
        }
    }
}
impl std::error::Error for TunnelError {}

/// An open route to the server. Dropping it closes the tunnel, if there is one.
#[derive(Debug)]
pub struct Route {
    base_url: String,
    _ssh: Option<Child>,
}

impl Route {
    /// e.g. `http://127.0.0.1:40123`, no trailing slash.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Process id of the `ssh` behind this route. For tests.
    #[doc(hidden)]
    pub fn ssh_pid(&self) -> Option<u32> {
        self._ssh.as_ref().map(Child::id)
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        if let Some(mut child) = self._ssh.take() {
            stop(&mut child);
        }
    }
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Open routes to several targets through one connection. Dropping it closes them all.
#[derive(Debug)]
pub struct Routes {
    base_urls: Vec<String>,
    _ssh: Option<Child>,
}

impl Routes {
    /// One per target, in the order asked for; no trailing slash.
    pub fn base_urls(&self) -> &[String] {
        &self.base_urls
    }

    #[doc(hidden)]
    pub fn ssh_pid(&self) -> Option<u32> {
        self._ssh.as_ref().map(Child::id)
    }
}

impl Drop for Routes {
    fn drop(&mut self) {
        if let Some(mut child) = self._ssh.take() {
            stop(&mut child);
        }
    }
}

/// Which programs `open` runs. Only tests construct anything but the default.
#[doc(hidden)]
pub struct Programs {
    /// Program followed by any leading arguments.
    pub ssh: Vec<OsString>,
    /// Value of `SSH_ASKPASS`; `None` means this executable.
    pub askpass: Option<PathBuf>,
    /// How long to wait for the forward when nobody has to type anything.
    pub timeout: Duration,
}

impl Default for Programs {
    fn default() -> Self {
        Self { ssh: vec!["ssh".into()], askpass: None, timeout: Duration::from_secs(30) }
    }
}

/// Open the tunnel (or just build the URL for a direct connection) and wait until usable.
pub fn open(server: &Server, auth: Auth) -> Result<Route, TunnelError> {
    open_with(server, auth, &Programs::default())
}

#[doc(hidden)]
pub fn open_with(server: &Server, auth: Auth, programs: &Programs) -> Result<Route, TunnelError> {
    let target = [(server.host.clone(), server.port)];
    let mut routes = open_many_with(server, &target, auth, programs)?;
    let base_url = routes.base_urls.pop().unwrap_or_default();
    Ok(Route { base_url, _ssh: routes._ssh.take() })
}

/// Like `open`, for several `(host, port)` targets over one SSH connection; the hosts
/// are as seen from the SSH machine. Without one the URLs lead to the targets directly.
pub fn open_many(server: &Server, targets: &[(String, u16)], auth: Auth) -> Result<Routes, TunnelError> {
    open_many_with(server, targets, auth, &Programs::default())
}

#[doc(hidden)]
pub fn open_many_with(
    server: &Server,
    targets: &[(String, u16)],
    auth: Auth,
    programs: &Programs,
) -> Result<Routes, TunnelError> {
    if targets.is_empty() {
        return Err(TunnelError::Other("there is nothing to connect to".into()));
    }
    let Some(ssh_host) = server.ssh_host.as_deref() else {
        let scheme = if server.https { "https" } else { "http" };
        let base_urls = targets
            .iter()
            .map(|(host, port)| format!("{scheme}://{}:{port}", bracketed(host)))
            .collect();
        return Ok(Routes { base_urls, _ssh: None });
    };
    // `config::load` checks this too, but these become arguments of another program.
    let hosts = targets.iter().map(|(host, _)| host.as_str());
    for word in [Some(ssh_host), server.ssh_user.as_deref()].into_iter().flatten().chain(hosts) {
        if word.starts_with('-') || word.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(TunnelError::Other("invalid character in a server setting".into()));
        }
    }
    for attempt in 1.. {
        match attempt_tunnel(server, ssh_host, targets, &auth, programs) {
            Ok(routes) => return Ok(routes),
            Err(Failure::PortTaken) if attempt < PORT_ATTEMPTS => {}
            Err(Failure::PortTaken) => {
                return Err(TunnelError::Other("could not get a free local port for the tunnel".into()))
            }
            Err(Failure::Tunnel(e)) => return Err(e),
        }
    }
    unreachable!()
}

enum Failure {
    PortTaken,
    Tunnel(TunnelError),
}

fn other(text: impl Into<String>) -> Failure {
    Failure::Tunnel(TunnelError::Other(text.into()))
}

fn bracketed(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// `count` different ports: all are held until the last one has been chosen.
fn free_ports(count: usize) -> io::Result<Vec<u16>> {
    let held = (0..count)
        .map(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
        .collect::<io::Result<Vec<_>>>()?;
    held.iter().map(|l| Ok(l.local_addr()?.port())).collect()
}

fn ssh_args(
    server: &Server,
    ssh_host: &str,
    targets: &[(String, u16)],
    auth: &Auth,
    local: &[u16],
) -> Vec<String> {
    let mut args: Vec<String> = vec!["-N".into(), "-T".into()];
    let prompts = if matches!(auth, Auth::Terminal) { 3 } else { 1 };
    let mut options = vec![
        "ExitOnForwardFailure=yes".to_string(),
        "ConnectTimeout=10".into(),
        "ServerAliveInterval=15".into(),
        "ServerAliveCountMax=3".into(),
        format!("NumberOfPasswordPrompts={prompts}"),
        // A shared (multiplexed) connection would keep the forward open after we
        // kill our process.
        "ControlMaster=no".into(),
        "ControlPath=none".into(),
    ];
    match auth {
        Auth::KeyOnly => options.push("BatchMode=yes".into()),
        Auth::Password(_) => {
            options.push("BatchMode=no".into());
            options.push("PreferredAuthentications=publickey,keyboard-interactive,password".into());
        }
        Auth::Terminal => {}
    }
    for option in options {
        args.push("-o".into());
        args.push(option);
    }
    for ((host, port), local) in targets.iter().zip(local) {
        args.push("-L".into());
        args.push(format!("127.0.0.1:{local}:{}:{port}", bracketed(host)));
    }
    if let Some(port) = server.ssh_port {
        args.push("-p".into());
        args.push(port.to_string());
    }
    if let Some(user) = &server.ssh_user {
        args.push("-l".into());
        args.push(user.clone());
    }
    args.push("--".into());
    args.push(ssh_host.to_string());
    args
}

/// `PR_SET_PDEATHSIG` fires when the *thread* that spawned the child exits, not the
/// process. All children are therefore spawned by one thread that never exits.
fn spawn_from_keeper(command: Command) -> io::Result<Child> {
    type Request = (Command, Sender<io::Result<Child>>);
    static KEEPER: OnceLock<Mutex<Sender<Request>>> = OnceLock::new();
    let keeper = KEEPER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Request>();
        std::thread::spawn(move || {
            for (mut command, reply) in rx {
                if let Err(mpsc::SendError(Ok(mut child))) = reply.send(command.spawn()) {
                    stop(&mut child);
                }
            }
        });
        Mutex::new(tx)
    });
    let (tx, rx) = mpsc::channel();
    let gone = || io::Error::other("the process starter thread has stopped");
    keeper
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .send((command, tx))
        .map_err(|_| gone())?;
    rx.recv().map_err(|_| gone())?
}

fn die_with_parent(command: &mut Command) {
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) != 0 {
                return Err(io::Error::last_os_error());
            }
            // The parent may have died before the signal was armed.
            if libc::getppid() != parent {
                libc::_exit(255);
            }
            Ok(())
        });
    }
}

/// Keeps the end of `ssh`'s stderr, optionally passing it on to ours. Runs until the
/// pipe closes so a long-lived tunnel never blocks on a full pipe.
fn drain_stderr(mut pipe: impl Read + Send + 'static, show: bool) -> (Arc<Mutex<Vec<u8>>>, Receiver<()>) {
    let kept = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done_rx) = mpsc::channel();
    let shared = kept.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        loop {
            let n = match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            if show {
                let _ = io::stderr().write_all(&buf[..n]);
            }
            let mut kept = shared.lock().unwrap_or_else(|e| e.into_inner());
            kept.extend_from_slice(&buf[..n]);
            let excess = kept.len().saturating_sub(8192);
            kept.drain(..excess);
        }
        let _ = done_tx.send(());
    });
    (kept, done_rx)
}

/// Serves the password once over a unix socket in a private directory.
struct PasswordSocket {
    listener: UnixListener,
    // Dropped with the struct, which removes the socket.
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl PasswordSocket {
    fn new() -> io::Result<Self> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let dir = tempfile::Builder::new()
            .prefix("wheelsync-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(base)?;
        let path = dir.path().join("askpass");
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, _dir: dir, path })
    }

    /// True once the password has been handed over.
    fn serve(&self, password: &str) -> bool {
        let Ok((mut stream, _)) = self.listener.accept() else {
            return false;
        };
        if peer_uid(&stream) != Some(unsafe { libc::geteuid() }) {
            return false;
        }
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = stream.write_all(password.as_bytes());
        true
    }
}

fn peer_uid(stream: &UnixStream) -> Option<libc::uid_t> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` describe a writable ucred.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(cred.uid)
}

/// Whether process `pid` holds the socket listening on 127.0.0.1:`port`.
/// `None` if `/proc` does not let us tell.
fn listens(pid: u32, port: u16) -> Option<bool> {
    let table = std::fs::read_to_string("/proc/net/tcp").ok()?;
    let local = format!("{:08X}:{port:04X}", u32::from_ne_bytes([127, 0, 0, 1]));
    let inodes: Vec<String> = table
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            // Column 3 is the state; 0A is LISTEN.
            (f.len() > 9 && f[1] == local && f[3] == "0A").then(|| format!("socket:[{}]", f[9]))
        })
        .collect();
    if inodes.is_empty() {
        return Some(false);
    }
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    Some(fds.flatten().any(|fd| {
        std::fs::read_link(fd.path())
            .is_ok_and(|target| inodes.iter().any(|i| target.as_os_str() == i.as_str()))
    }))
}

fn attempt_tunnel(
    server: &Server,
    ssh_host: &str,
    targets: &[(String, u16)],
    auth: &Auth,
    programs: &Programs,
) -> Result<Routes, Failure> {
    let ports = free_ports(targets.len()).map_err(|e| other(format!("no local port available: {e}")))?;
    let (program, leading) = programs.ssh.split_first().ok_or_else(|| other("no ssh program"))?;
    let mut command = Command::new(program);
    command
        .args(leading)
        .args(ssh_args(server, ssh_host, targets, auth, &ports))
        .env_remove(SOCKET_VAR)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let terminal = matches!(auth, Auth::Terminal);
    if !terminal {
        command.stdin(Stdio::null()).env_remove("SSH_ASKPASS_REQUIRE");
    }
    let mut socket = None;
    if let Auth::Password(_) = auth {
        let askpass = match &programs.askpass {
            Some(path) => path.clone(),
            None => std::env::current_exe()
                .map_err(|e| other(format!("cannot find this program for SSH_ASKPASS: {e}")))?,
        };
        let s = PasswordSocket::new()
            .map_err(|e| other(format!("cannot create the password socket: {e}")))?;
        command
            .env("SSH_ASKPASS", askpass)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(SOCKET_VAR, &s.path);
        socket = Some(s);
    }
    die_with_parent(&mut command);

    let mut child = spawn_from_keeper(command).map_err(|e| other(format!("cannot run ssh: {e}")))?;
    let (stderr, stderr_done) = match child.stderr.take() {
        Some(pipe) => drain_stderr(pipe, terminal),
        None => {
            stop(&mut child);
            return Err(other("cannot read ssh's messages"));
        }
    };
    // Owns the child from here on: every early return kills it.
    let base_urls = ports.iter().map(|port| format!("http://127.0.0.1:{port}")).collect();
    let mut routes = Routes { base_urls, _ssh: Some(child) };
    let started = Instant::now();
    loop {
        if let (Some(s), Auth::Password(password)) = (&socket, auth) {
            if s.serve(password) {
                socket = None;
            }
        }
        let Some(child) = routes._ssh.as_mut() else {
            return Err(other("ssh is gone"));
        };
        match child.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) => {
                let _ = stderr_done.recv_timeout(Duration::from_millis(500));
                let text = stderr.lock().unwrap_or_else(|e| e.into_inner());
                return Err(classify(server, status, &String::from_utf8_lossy(&text)));
            }
            Err(e) => return Err(other(format!("cannot watch ssh: {e}"))),
        }
        // Something else may have taken a port: only accept listeners that are ssh's.
        let pid = child.id();
        let ready = ports.iter().all(|&port| {
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            listens(pid, port) != Some(false)
                && TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok()
        });
        if ready && matches!(child.try_wait(), Ok(None)) {
            return Ok(routes);
        }
        if !terminal && started.elapsed() > programs.timeout {
            return Err(other(format!(
                "no tunnel after {} seconds",
                programs.timeout.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn classify(server: &Server, status: ExitStatus, stderr: &str) -> Failure {
    let has = |needle: &str| stderr.contains(needle);
    if has("Address already in use") || has("cannot listen to port") {
        return Failure::PortTaken;
    }
    let host = server.ssh_host.as_deref().unwrap_or_default();
    let target = match &server.ssh_user {
        Some(user) => format!("{user}@{host}"),
        None => host.to_string(),
    };
    let command = match server.ssh_port {
        Some(port) if port != 22 => format!("ssh -p {port} {target}"),
        _ => format!("ssh {target}"),
    };
    if has("REMOTE HOST IDENTIFICATION HAS CHANGED") || has("REVOKED HOST KEY") || has("POSSIBLE DNS SPOOFING") {
        return Failure::Tunnel(TunnelError::HostKey(format!(
            "WARNING: the SSH host key of {host} has CHANGED or is revoked. Stop, and find out why \
             before connecting again: someone may be impersonating the server. `{command}` shows \
             the details."
        )));
    }
    if has("Host key verification failed") || has("host key is known for") {
        return Failure::Tunnel(TunnelError::HostKey(format!(
            "The SSH host key of {host} is not known yet (or could not be verified). Run `{command}` \
             once by hand, check the fingerprint it shows against the server's, then try again."
        )));
    }
    if has("Permission denied (") || has("Permission denied, please try again") || has("Too many authentication failures") {
        return Failure::Tunnel(TunnelError::AuthFailed);
    }
    let lines: Vec<String> = stderr
        .lines()
        .map(|l| l.chars().filter(|c| !c.is_control()).collect::<String>())
        .filter(|l| !l.trim().is_empty())
        .collect();
    let tail = lines[lines.len().saturating_sub(3)..].join("; ");
    if tail.is_empty() {
        other(format!("ssh ended unexpectedly ({status})"))
    } else {
        other(tail)
    }
}

/// If this process was started by `ssh` as its askpass helper, answer and return the exit code.
/// `main` calls this before anything else. Answers password prompts only, never yes/no questions.
pub fn askpass_main() -> Option<i32> {
    std::env::var_os(SOCKET_VAR)?;
    let prompt = std::env::args_os().nth(1).unwrap_or_default();
    askpass_answer(&prompt.to_string_lossy(), &mut io::stdout())
}

#[doc(hidden)]
pub fn askpass_answer(prompt: &str, out: &mut dyn Write) -> Option<i32> {
    let path = std::env::var_os(SOCKET_VAR)?;
    let prompt = prompt.trim().to_lowercase();
    let is_password = prompt.ends_with("password:")
        && !["passphrase", "yes/no", "fingerprint"].iter().any(|w| prompt.contains(w));
    if !is_password {
        return Some(1);
    }
    let mut password = String::new();
    let received = UnixStream::connect(path).and_then(|mut stream| {
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.read_to_string(&mut password)
    });
    let answered = matches!(received, Ok(n) if n > 0)
        && writeln!(out, "{password}").and_then(|()| out.flush()).is_ok();
    Some(if answered { 0 } else { 1 })
}
