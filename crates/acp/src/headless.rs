//! Bounded stdio transport without Axel's store, identity, or terminal host.

use agent_client_protocol::{Client, ConnectTo, Lines};
use std::{io, path::Path, process::Stdio};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
};

/// Large enough for structured tool results, bounded before JSON parsing.
pub const FRAME_BYTES_MAX: usize = 1024 * 1024;
/// Bound requests and unrelated notifications as well as useful updates.
const FRAMES_MAX: u32 = 16_384;
/// Bound total traffic even when a peer sends unrelated notifications.
const SESSION_BYTES_MAX: usize = 64 * 1024 * 1024;
/// A killed local child should reap immediately; bound OS cleanup failures.
const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Owns the adapter's process group. Dropping also kills wrapper descendants.
pub struct Process {
    child: Child,
}

impl Process {
    /// Kill the group and reap the direct child before returning.
    pub async fn shutdown(mut self) -> io::Result<()> {
        self.kill_group()?;
        tokio::time::timeout(SHUTDOWN_TIMEOUT, self.child.wait())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "adapter shutdown timed out"))??;
        Ok(())
    }

    fn kill_group(&self) -> io::Result<()> {
        let Some(id) = self.child.id() else {
            return Ok(());
        };
        let pid = i32::try_from(id).map_err(|_| io::Error::other("process id exceeds pid_t"))?;
        assert!(pid > 0);
        // SAFETY: the child starts its own process group. ESRCH means it has exited.
        if unsafe { libc::killpg(pid, libc::SIGKILL) } == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Err(error) = self.kill_group() {
            // Drop cannot return errors. Explicit shutdown exposes this failure to callers.
            eprintln!("axel-acp: process group cleanup failed: {error}");
        }
    }
}

/// Start an explicitly configured adapter. Stderr is discarded and the
/// environment is cleared so embedding credentials are never inherited.
/// This does not sandbox the executable's own filesystem or network access.
pub fn spawn(
    executable: &Path,
    arguments: &[String],
    cwd: &Path,
    environment: &[(String, String)],
) -> io::Result<(Process, impl ConnectTo<Client> + 'static)> {
    if !executable.is_absolute() || !cwd.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "executable and cwd must be absolute",
        ));
    }
    let child = Command::new(executable)
        .args(arguments)
        .current_dir(cwd)
        .env_clear()
        .envs(environment.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    let mut process = Process { child };
    let stdin = process.child.stdin.take().expect("piped stdin");
    let stdout = process.child.stdout.take().expect("piped stdout");
    let incoming = incoming_lines(stdout);
    let outgoing = futures::sink::unfold(stdin, |mut writer, line: String| async move {
        if line.len() > FRAME_BYTES_MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "outgoing ACP frame exceeds limit",
            ));
        }
        writer.write_all(line.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        Ok::<_, io::Error>(writer)
    });
    Ok((process, Lines::new(outgoing, incoming)))
}

fn incoming_lines(
    stdout: tokio::process::ChildStdout,
) -> impl futures::Stream<Item = io::Result<String>> {
    futures::stream::try_unfold(
        (BufReader::new(stdout), 0u32, 0usize),
        |(mut reader, frames, bytes)| async move {
            if frames >= FRAMES_MAX || bytes >= SESSION_BYTES_MAX {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ACP session traffic exceeds limit",
                ));
            }
            let line = read_frame(&mut reader).await?;
            if let Some(line) = line {
                let bytes = bytes + line.len();
                if bytes > SESSION_BYTES_MAX {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ACP session bytes exceed limit",
                    ));
                }
                Ok(Some((line, (reader, frames + 1, bytes))))
            } else {
                Ok(None)
            }
        },
    )
}

async fn read_frame(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    // Every iteration consumes at least one byte, with a fixed frame limit.
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if bytes.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ACP frame",
            ));
        }
        let newline = chunk.iter().position(|byte| *byte == b'\n');
        let count = newline.unwrap_or(chunk.len());
        if count > FRAME_BYTES_MAX - bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incoming ACP frame exceeds limit",
            ));
        }
        bytes.extend_from_slice(&chunk[..count]);
        reader.consume(count + usize::from(newline.is_some()));
        assert!(bytes.len() <= FRAME_BYTES_MAX);
        if newline.is_some() {
            return String::from_utf8(bytes)
                .map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_reaps_the_child() {
        let (process, _transport) = spawn(
            Path::new("/bin/sh"),
            &["-c".into(), "read value".into()],
            Path::new("/"),
            &[],
        )
        .unwrap();
        let pid = i32::try_from(process.child.id().unwrap()).unwrap();
        process.shutdown().await.unwrap();
        // SAFETY: signal zero probes existence without signalling another process.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }

    #[tokio::test]
    async fn bounded_frames_and_truncation() {
        let mut exact = vec![b'x'; FRAME_BYTES_MAX];
        exact.push(b'\n');
        assert_eq!(
            read_frame(&mut &exact[..]).await.unwrap().unwrap().len(),
            FRAME_BYTES_MAX
        );
        exact.insert(0, b'x');
        assert_eq!(
            read_frame(&mut &exact[..]).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_frame(&mut &b"broken"[..]).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(
            read_frame(&mut &b"\xff\n"[..]).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(read_frame(&mut &b""[..]).await.unwrap().is_none());
    }
}
