//! Ctrl+V in the composer: read the system clipboard through the platform's
//! own tool (`wl-paste` on Wayland, `xclip` on X11), with a timeout and a byte
//! cap, so an image can become an attachment chip.  No new dependency.
//!
//! macOS is not supported yet: there is no stock tool that writes the
//! clipboard's PNG bytes to stdout, and an `osascript` helper has not been
//! checked to emit real PNG bytes.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use axel_i18n::t;

/// Image types asked for, in order of preference (the formats a prompt carries).
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
/// Text larger than this is not a paste anyone means; the bracketed-paste path has no cap either, but a clipboard can hold anything.
const TEXT_BYTES_MAX: u64 = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(2);

/// Where the clipboard is read from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Wayland { program: PathBuf },
    X11 { program: PathBuf },
}

impl Source {
    fn program(&self) -> &Path {
        match self {
            Source::Wayland { program } | Source::X11 { program } => program,
        }
    }

    /// The types the clipboard offers, one per line.
    fn list_args(&self) -> Vec<&'static str> {
        match self {
            Source::Wayland { .. } => vec!["--list-types"],
            Source::X11 { .. } => vec!["-selection", "clipboard", "-t", "TARGETS", "-o"],
        }
    }

    fn image_args<'a>(&self, ty: &'a str) -> Vec<&'a str> {
        match self {
            Source::Wayland { .. } => vec!["--no-newline", "--type", ty],
            Source::X11 { .. } => vec!["-selection", "clipboard", "-t", ty, "-o"],
        }
    }

    fn text_args(&self) -> Vec<&'static str> {
        match self {
            Source::Wayland { .. } => vec!["--no-newline"],
            Source::X11 { .. } => vec!["-selection", "clipboard", "-t", "UTF8_STRING", "-o"],
        }
    }
}

/// What the clipboard holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Clip {
    Image(Vec<u8>),
    Text(String),
    Empty,
}

/// The clipboard reader a composer uses, and where its images are staged.
#[derive(Clone, Debug)]
pub(crate) struct Clipboard {
    /// `None`: no supported clipboard here (macOS, a bare console).
    pub source: Option<Source>,
    /// Where pasted images are staged (`~/.axel/attachments`).
    pub dir: PathBuf,
    /// The most bytes an image may have: the ACP inline limit, so a pasted image is always sent inline.
    pub limit: u64,
    pub timeout: Duration,
}

impl Clipboard {
    /// The clipboard of this session: Wayland when `$WAYLAND_DISPLAY` is set,
    /// else X11 when `$DISPLAY` is.  Reads the environment only.
    pub fn detect() -> Self {
        let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        let source = if cfg!(target_os = "macos") {
            None
        } else if set("WAYLAND_DISPLAY") {
            Some(Source::Wayland { program: "wl-paste".into() })
        } else if set("DISPLAY") {
            Some(Source::X11 { program: "xclip".into() })
        } else {
            None
        };
        Clipboard { source, dir: staging_dir(), limit: axel_acp::attach::MAX_INLINE_IMAGE_BYTES, timeout: TIMEOUT }
    }

    /// Read the clipboard: an image when it offers one, else its text.
    pub fn read(&self) -> Result<Clip, String> {
        let Some(source) = &self.source else {
            return Err(if cfg!(target_os = "macos") {
                t!("pasting images needs Linux for now; drop the file in or pick it with Ctrl+G").to_string()
            } else {
                t!("no clipboard here: pasting images needs Wayland or X11").to_string()
            });
        };
        let program = source.program();
        let types = match self.run(program, &source.list_args(), TEXT_BYTES_MAX)? {
            Output::Done(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            // `wl-paste` fails with "No selection" on an empty clipboard; xclip similarly.
            Output::Failed | Output::TooLarge => return Ok(Clip::Empty),
        };
        let offered: Vec<&str> = types.lines().map(str::trim).collect();
        if let Some(ty) = IMAGE_TYPES.iter().find(|ty| offered.contains(ty)) {
            return match self.run(program, &source.image_args(ty), self.limit)? {
                Output::Done(bytes) if bytes.is_empty() => Ok(Clip::Empty),
                Output::Done(bytes) => Ok(Clip::Image(bytes)),
                Output::TooLarge => Err(t!("the clipboard image is larger than {limit} bytes; save it and attach a smaller copy", limit = self.limit)),
                Output::Failed => Err(t!("could not read the clipboard image").to_string()),
            };
        }
        if offered.is_empty() {
            return Ok(Clip::Empty);
        }
        match self.run(program, &source.text_args(), TEXT_BYTES_MAX)? {
            Output::Done(bytes) if bytes.is_empty() => Ok(Clip::Empty),
            Output::Done(bytes) => Ok(Clip::Text(String::from_utf8_lossy(&bytes).into_owned())),
            Output::TooLarge => Err(t!("the clipboard text is too large to paste").to_string()),
            // Only non-text types (a file manager's copy, say): nothing to paste.
            Output::Failed => Ok(Clip::Empty),
        }
    }

    /// Run `program args`, reading at most `limit` bytes of its output.
    fn run(&self, program: &Path, args: &[&str], limit: u64) -> Result<Output, String> {
        let name = program.display().to_string();
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => t!("pasting images needs {program}; install it", program = name),
                _ => t!("could not run {program}: {error}", program = name, error = e),
            })?;
        let stdout = child.stdout.take().expect("stdout is piped");
        // Read on a thread so a stuck tool cannot outlast the timeout.
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = stdout.take(limit + 1).read_to_end(&mut bytes);
            result.map(|_| bytes)
        });
        let deadline = Instant::now() + self.timeout;
        let timed_out = |child: &mut std::process::Child| {
            let _ = child.kill();
            let _ = child.wait();
            t!("{program} did not answer in time", program = name)
        };
        while !reader.is_finished() {
            if Instant::now() >= deadline {
                return Err(timed_out(&mut child));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let read = reader.join().map_err(|_| t!("could not read the clipboard").to_string())?;
        let bytes = read.map_err(|e| t!("could not read the clipboard: {error}", error = e))?;
        if bytes.len() as u64 > limit {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Output::TooLarge);
        }
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => return Err(timed_out(&mut child)),
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => return Err(t!("could not run {program}: {error}", program = name, error = e)),
            }
        };
        Ok(if status.success() { Output::Done(bytes) } else { Output::Failed })
    }
}

enum Output {
    Done(Vec<u8>),
    TooLarge,
    Failed,
}

/// `$AXEL_HOME/attachments`, else `~/.axel/attachments`: the directory the
/// web pane stages its uploads in too.
pub(crate) fn staging_dir() -> PathBuf {
    let home = std::env::var_os("AXEL_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".axel"));
    home.join("attachments")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    pub(crate) const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    /// A fake `wl-paste` in `dir` that offers `types` (space-separated) and
    /// prints `image` for an image type, `text` otherwise.
    pub(crate) fn fake_wl_paste(dir: &Path, types: &str, image: &Path, text: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let program = dir.join(format!("wl-paste-{}", N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let listed: Vec<String> = types.split_whitespace().map(|t| format!("'{t}'")).collect();
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n  --list-types) [ -n \"{any}\" ] || {{ echo 'No selection' >&2; exit 1; }}; printf '%s\\n' {listed} ;;\n  *--type\\ image/*) cat '{image}' ;;\n  *) printf '%s' '{text}' ;;\nesac\n",
            any = if listed.is_empty() { "" } else { "y" },
            listed = listed.join(" "),
            image = image.display(),
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Another test's fork may briefly hold the new file open for writing (ETXTBSY).
        for _ in 0..100 {
            match Command::new(&program).arg("--list-types").output() {
                Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
                _ => break,
            }
        }
        program
    }

    pub(crate) fn clipboard(program: PathBuf, dir: &Path) -> Clipboard {
        Clipboard { source: Some(Source::Wayland { program }), dir: dir.join("attachments"), limit: axel_acp::attach::MAX_INLINE_IMAGE_BYTES, timeout: Duration::from_secs(5) }
    }

    #[test]
    fn reads_an_image_before_text_and_text_otherwise() {
        let d = tempfile::tempdir().unwrap();
        let image = d.path().join("shot.png");
        std::fs::write(&image, PNG).unwrap();
        let program = fake_wl_paste(d.path(), "text/plain image/jpeg image/png", &image, "hello");
        assert_eq!(clipboard(program, d.path()).read(), Ok(Clip::Image(PNG.to_vec())));
        let program = fake_wl_paste(d.path(), "text/plain;charset=utf-8 UTF8_STRING", &image, "hello world");
        assert_eq!(clipboard(program, d.path()).read(), Ok(Clip::Text("hello world".into())));
        let program = fake_wl_paste(d.path(), "", &image, "");
        assert_eq!(clipboard(program, d.path()).read(), Ok(Clip::Empty));
    }

    #[test]
    fn an_image_over_the_limit_is_refused_and_one_at_it_is_read() {
        let d = tempfile::tempdir().unwrap();
        let limit = axel_acp::attach::MAX_INLINE_IMAGE_BYTES as usize;
        let image = d.path().join("big.png");
        let mut bytes = PNG.to_vec();
        bytes.resize(limit, 0);
        std::fs::write(&image, &bytes).unwrap();
        let program = fake_wl_paste(d.path(), "image/png", &image, "");
        assert!(matches!(clipboard(program.clone(), d.path()).read(), Ok(Clip::Image(b)) if b.len() == limit));
        bytes.push(0);
        std::fs::write(&image, &bytes).unwrap();
        let e = clipboard(program, d.path()).read().unwrap_err();
        assert!(e.contains("larger than"), "{e}");
    }

    #[test]
    fn a_missing_tool_a_stuck_tool_and_no_clipboard_say_so() {
        let d = tempfile::tempdir().unwrap();
        let e = clipboard(d.path().join("no-such-wl-paste"), d.path()).read().unwrap_err();
        assert!(e.contains("no-such-wl-paste"), "{e}");
        let stuck = d.path().join("stuck");
        std::fs::write(&stuck, "#!/bin/sh\n[ \"$1\" = --list-types ] && [ -n \"$WARM\" ] && exit 0\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o755)).unwrap();
        for _ in 0..100 {
            match Command::new(&stuck).arg("--list-types").env("WARM", "1").output() {
                Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
                _ => break,
            }
        }
        let mut c = clipboard(stuck, d.path());
        c.timeout = Duration::from_millis(200);
        let started = Instant::now();
        let e = c.read().unwrap_err();
        assert!(e.contains("in time"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(5));
        c.source = None;
        assert!(c.read().is_err());
    }
}
