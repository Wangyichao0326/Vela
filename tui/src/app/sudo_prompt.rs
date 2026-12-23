//! Private askpass transport for sudo authentication in the composer.

use std::env;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use zeroize::{Zeroize, Zeroizing};

const HELPER_NAME: &str = "vela-sudo-askpass";
const SOCKET_NAME: &str = "prompt.sock";
const SOCKET_ENV: &str = "VELA_SUDO_ASKPASS_SOCKET";
const MAX_PROMPT_BYTES: usize = 4096;
const MAX_PASSWORD_BYTES: usize = 4096;
const IPC_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) struct AskpassChannel {
    dir: tempfile::TempDir,
    listener: UnixListener,
}

impl AskpassChannel {
    pub(super) fn new() -> io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("vela-sudo-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        symlink(env::current_exe()?, dir.path().join(HELPER_NAME))?;
        let listener = UnixListener::bind(dir.path().join(SOCKET_NAME))?;
        Ok(Self { dir, listener })
    }

    pub(super) fn helper_path(&self) -> PathBuf {
        self.dir.path().join(HELPER_NAME)
    }

    pub(super) fn socket_path(&self) -> PathBuf {
        self.dir.path().join(SOCKET_NAME)
    }

    pub(super) async fn next_prompt(&self) -> io::Result<PasswordPrompt> {
        let (mut socket, _) = self.listener.accept().await?;
        let mut bytes = Vec::new();
        tokio::time::timeout(
            IPC_TIMEOUT,
            (&mut socket)
                .take(MAX_PROMPT_BYTES as u64)
                .read_to_end(&mut bytes),
        )
        .await??;
        let label = String::from_utf8_lossy(&bytes)
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect::<String>()
            .trim()
            .to_owned();
        Ok(PasswordPrompt {
            socket,
            label,
            password: Zeroizing::new(Vec::with_capacity(MAX_PASSWORD_BYTES)),
            mask_len: 0,
        })
    }
}

pub(super) struct PasswordPrompt {
    socket: UnixStream,
    label: String,
    password: Zeroizing<Vec<u8>>,
    mask_len: usize,
}

impl PasswordPrompt {
    pub(super) fn view(&self) -> (String, usize) {
        (self.label.clone(), self.mask_len)
    }

    pub(super) fn insert(&mut self, ch: char) {
        if ch.is_control() || self.password.len() + ch.len_utf8() > MAX_PASSWORD_BYTES {
            return;
        }
        let mut buf = Zeroizing::new([0; 4]);
        self.password
            .extend_from_slice(ch.encode_utf8(&mut *buf).as_bytes());
        self.mask_len += 1;
    }

    pub(super) fn backspace(&mut self) {
        if let Some(start) = self.password.iter().rposition(|byte| byte & 0xc0 != 0x80) {
            self.password[start..].zeroize();
            self.password.truncate(start);
            self.mask_len -= 1;
        }
    }

    pub(super) fn clear(&mut self) {
        self.password.zeroize();
        self.mask_len = 0;
    }

    pub(super) async fn submit(mut self) -> io::Result<()> {
        tokio::time::timeout(IPC_TIMEOUT, async {
            self.socket.write_all(&self.password).await?;
            self.socket.write_all(b"\n").await?;
            self.socket.shutdown().await
        })
        .await?
    }
}

pub(super) fn helper_main() -> Option<ExitCode> {
    let mut args = env::args_os();
    let executable = args.next()?;
    let path = Path::new(&executable);
    if path.file_name()? != HELPER_NAME {
        return None;
    }
    let socket = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| path.join(SOCKET_NAME))
        .or_else(|| env::var_os(SOCKET_ENV).map(PathBuf::from));
    let prompt = args.next().unwrap_or_default();
    Some(
        if socket.is_some_and(|socket| relay(&socket, prompt.as_encoded_bytes()).is_ok()) {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        },
    )
}

fn relay(socket: &Path, prompt: &[u8]) -> io::Result<()> {
    let mut stream = std::os::unix::net::UnixStream::connect(socket)?;
    stream.write_all(&prompt[..prompt.len().min(MAX_PROMPT_BYTES)])?;
    stream.shutdown(Shutdown::Write)?;

    let mut password = Zeroizing::new(Vec::with_capacity(MAX_PASSWORD_BYTES + 1));
    stream
        .take(MAX_PASSWORD_BYTES as u64 + 1)
        .read_to_end(&mut password)?;
    if password.last() != Some(&b'\n') {
        return Err(io::Error::other("sudo prompt cancelled"));
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(&password)?;
    stdout.flush()
}
