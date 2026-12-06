//! Turning a prompt's text and file attachments into ACP content blocks.

use std::path::{Path, PathBuf};

use agent_client_protocol::schema::v1 as acp;
use base64::Engine;

/// Inline images larger than this are sent as links instead.
pub const MAX_INLINE_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

/// The name prefix of an image [`stage_image`] saved.
pub const STAGED_PREFIX: &str = "image-";

/// The extension for an image's bytes, by magic number: PNG, JPEG, GIF or WebP.
pub fn image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") { return Some(".png") }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) { return Some(".jpg") }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") { return Some(".gif") }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") { return Some(".webp") }
    None
}

/// Save an image's bytes in `dir` under a generated name (`image-…` plus the
/// extension its bytes say), refusing more than `limit` bytes or an unknown format.
pub fn stage_image(bytes: &[u8], dir: &Path, limit: u64) -> anyhow::Result<PathBuf> {
    use anyhow::Context;
    use std::io::Write;
    let len = bytes.len() as u64;
    anyhow::ensure!(len <= limit, "{}", axel_i18n::t!("the image is {size} bytes; the limit is {limit}", size = len, limit = limit));
    let extension = image_extension(bytes).context(axel_i18n::t!("use a PNG, JPEG, GIF or WebP image"))?;
    std::fs::create_dir_all(dir).context(axel_i18n::t!("creating the attachment directory"))?;
    // A generated name: nothing a client sends can name a file outside `dir`.
    let mut file = tempfile::Builder::new().prefix(STAGED_PREFIX).suffix(extension).tempfile_in(dir)?;
    file.write_all(bytes).context(axel_i18n::t!("saving the image"))?;
    let path = file.into_temp_path().keep().context(axel_i18n::t!("keeping the image"))?;
    anyhow::ensure!(path.metadata()?.len() == len, "{}", axel_i18n::t!("the image was not saved completely"));
    debug_assert!(is_staged(&path, dir));
    Ok(path)
}

/// Whether `path` is a file [`stage_image`] made directly in `dir`.
pub fn is_staged(path: &Path, dir: &Path) -> bool {
    let named = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(STAGED_PREFIX) && image_extension_of_name(n));
    if !named {
        return false;
    }
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let parent = path.parent().map(canon);
    parent.is_some_and(|p| p == canon(dir)) && path.symlink_metadata().is_ok_and(|m| m.is_file())
}

fn image_extension_of_name(name: &str) -> bool {
    [".png", ".jpg", ".gif", ".webp"].iter().any(|e| name.ends_with(e))
}

/// Refresh the mtime of the staged images among `paths`: the lease a draft
/// holds so `axel gc` leaves them alone.  Other files are never touched.
pub fn hold_staged(paths: &[PathBuf], dir: &Path) {
    let now = std::time::SystemTime::now();
    for path in paths.iter().filter(|p| is_staged(p, dir)) {
        if let Ok(file) = std::fs::File::options().append(true).open(path) {
            let _ = file.set_modified(now);
        }
    }
}

/// What the agent said it accepts in `session/prompt` (from `initialize`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PromptCaps {
    pub image: bool,
    pub embedded_context: bool,
}

impl From<&acp::PromptCapabilities> for PromptCaps {
    fn from(c: &acp::PromptCapabilities) -> Self {
        PromptCaps {
            image: c.image,
            embedded_context: c.embedded_context,
        }
    }
}

/// Build the blocks for one prompt: the text first (if non-empty), then one
/// block per attachment (inline `image` when the agent accepts images and the
/// file is a small enough image, else a `resource_link`), then a text block
/// listing the attached paths so agents without fs access still know them.
/// `warn` receives one line per attachment that could not be inlined/stat'ed.
pub fn build_prompt_blocks(
    text: &str,
    attachments: &[PathBuf],
    caps: PromptCaps,
    warn: &mut dyn FnMut(String),
) -> Vec<acp::ContentBlock> {
    let mut blocks = Vec::new();
    if !text.is_empty() {
        blocks.push(acp::ContentBlock::Text(acp::TextContent::new(text)));
    }
    if attachments.is_empty() {
        return blocks;
    }
    let mut listed = Vec::new();
    for path in attachments {
        let abs = absolutize(path);
        listed.push(abs.display().to_string());
        blocks.push(attachment_block(&abs, caps, warn));
    }
    let mut listing = String::from("Attached files:");
    for p in &listed {
        listing.push_str("\n- ");
        listing.push_str(p);
    }
    blocks.push(acp::ContentBlock::Text(acp::TextContent::new(listing)));
    blocks
}

/// One attachment's block: the image inline when the agent takes images
/// and it is small enough to read, else a link to the file.
fn attachment_block(abs: &Path, caps: PromptCaps, warn: &mut dyn FnMut(String)) -> acp::ContentBlock {
    let mime = mime_for(abs);
    let size = std::fs::metadata(abs).map(|m| m.len()).ok();
    if size.is_none() {
        warn(axel_i18n::t!("attachment not found: {path}", path = abs.display()));
    }
    if caps.image
        && is_image(abs)
        && let Some(len) = size
    {
        if len > MAX_INLINE_IMAGE_BYTES {
            warn(axel_i18n::t!(
                "{path} is {size} bytes (> {limit}); sending as a link",
                path = abs.display(), size = len, limit = MAX_INLINE_IMAGE_BYTES,
            ));
        } else {
            match std::fs::read(abs) {
                Ok(bytes) => {
                    let data = base64::prelude::BASE64_STANDARD.encode(bytes);
                    return acp::ContentBlock::Image(
                        acp::ImageContent::new(data, mime.unwrap_or("image/*")).uri(file_uri(abs)),
                    );
                }
                Err(e) => warn(axel_i18n::t!("cannot read {path}: {error}; sending as a link", path = abs.display(), error = e)),
            }
        }
    }
    let name = abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| abs.display().to_string());
    let mut link = acp::ResourceLink::new(name, file_uri(abs));
    if let Some(m) = mime {
        link = link.mime_type(m.to_string());
    }
    if let Some(len) = size {
        // Saturating: no file is 2^63 bytes, and the size is only a hint.
        link = link.size(i64::try_from(len).unwrap_or(i64::MAX));
    }
    acp::ContentBlock::ResourceLink(link)
}

/// Absolute path strings for the `attachments` field of a UserMessage item.
pub fn attachment_paths(attachments: &[PathBuf]) -> Vec<String> {
    attachments
        .iter()
        .map(|p| absolutize(p).display().to_string())
        .collect()
}

fn absolutize(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    }
}

fn file_uri(abs: &Path) -> String {
    format!("file://{}", abs.display())
}

fn ext(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Whether the file is an image by extension (png/jpg/jpeg/gif/webp).
pub fn is_image(p: &Path) -> bool {
    matches!(ext(p).as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp")
}

/// A MIME type guessed from the extension, if we know one.
pub fn mime_for(p: &Path) -> Option<&'static str> {
    Some(match ext(p).as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "json" => "application/json",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "csv" => "text/csv",
        "pdf" => "application/pdf",
        "rs" => "text/x-rust",
        "py" => "text/x-python",
        "js" | "mjs" => "text/javascript",
        "ts" => "text/typescript",
        "sh" => "text/x-shellscript",
        "swift" => "text/x-swift",
        "go" => "text/x-go",
        "zip" => "application/zip",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(blocks: &[acp::ContentBlock]) -> Vec<&'static str> {
        blocks
            .iter()
            .map(|b| match b {
                acp::ContentBlock::Text(_) => "text",
                acp::ContentBlock::Image(_) => "image",
                acp::ContentBlock::ResourceLink(_) => "link",
                _ => "other",
            })
            .collect()
    }

    #[test]
    fn text_only() {
        let mut warns = Vec::new();
        let b = build_prompt_blocks("hi", &[], PromptCaps::default(), &mut |w| warns.push(w));
        assert_eq!(kinds(&b), ["text"]);
        assert!(build_prompt_blocks("", &[], PromptCaps::default(), &mut |_| {}).is_empty());
        assert!(warns.is_empty());
    }

    #[test]
    fn images_inline_only_when_supported() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("shot.png");
        std::fs::write(&png, b"\x89PNG....").unwrap();
        let notes = dir.path().join("notes.md");
        std::fs::write(&notes, "# hi").unwrap();
        let files = vec![png.clone(), notes.clone()];

        let b = build_prompt_blocks(
            "look",
            &files,
            PromptCaps {
                image: true,
                embedded_context: false,
            },
            &mut |_| {},
        );
        assert_eq!(kinds(&b), ["text", "image", "link", "text"]);
        let acp::ContentBlock::Image(img) = &b[1] else {
            unreachable!()
        };
        assert_eq!(img.mime_type, "image/png");
        assert_eq!(
            img.data,
            base64::prelude::BASE64_STANDARD.encode(b"\x89PNG....")
        );
        assert_eq!(
            img.uri.as_deref(),
            Some(format!("file://{}", png.display()).as_str())
        );
        let acp::ContentBlock::ResourceLink(link) = &b[2] else {
            unreachable!()
        };
        assert_eq!(link.name, "notes.md");
        assert_eq!(link.uri, format!("file://{}", notes.display()));
        assert_eq!(link.mime_type.as_deref(), Some("text/markdown"));
        assert_eq!(link.size, Some(4));
        let acp::ContentBlock::Text(t) = &b[3] else {
            unreachable!()
        };
        assert_eq!(
            t.text,
            format!(
                "Attached files:\n- {}\n- {}",
                png.display(),
                notes.display()
            )
        );

        let b = build_prompt_blocks("look", &files, PromptCaps::default(), &mut |_| {});
        assert_eq!(kinds(&b), ["text", "link", "link", "text"]);
        let acp::ContentBlock::ResourceLink(link) = &b[1] else {
            unreachable!()
        };
        assert_eq!(link.mime_type.as_deref(), Some("image/png"));
    }

    #[test]
    fn oversized_images_become_links_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.jpg");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_INLINE_IMAGE_BYTES + 1).unwrap();
        let mut warns = Vec::new();
        let b = build_prompt_blocks(
            "",
            std::slice::from_ref(&big),
            PromptCaps {
                image: true,
                embedded_context: true,
            },
            &mut |w| warns.push(w),
        );
        assert_eq!(kinds(&b), ["link", "text"]);
        assert_eq!(warns.len(), 1);
        assert!(warns[0].contains("sending as a link"), "{warns:?}");
    }

    #[test]
    fn missing_files_still_get_linked_and_warned() {
        let mut warns = Vec::new();
        let p = PathBuf::from("/definitely/missing.pdf");
        let b = build_prompt_blocks(
            "x",
            std::slice::from_ref(&p),
            PromptCaps {
                image: true,
                embedded_context: false,
            },
            &mut |w| warns.push(w),
        );
        assert_eq!(kinds(&b), ["text", "link", "text"]);
        let acp::ContentBlock::ResourceLink(link) = &b[1] else {
            unreachable!()
        };
        assert_eq!(link.mime_type.as_deref(), Some("application/pdf"));
        assert_eq!(link.size, None);
        assert_eq!(warns, vec!["attachment not found: /definitely/missing.pdf"]);
    }

    #[test]
    fn staged_images_take_generated_names_up_to_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let png = |len: usize| {
            let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
            b.resize(len, 0);
            b
        };
        // Exactly the ACP inline limit is staged; one byte more is refused.
        let at = png(MAX_INLINE_IMAGE_BYTES as usize);
        let path = stage_image(&at, dir.path(), MAX_INLINE_IMAGE_BYTES).unwrap();
        assert_eq!(path.parent(), Some(dir.path()));
        assert!(path.file_name().unwrap().to_str().unwrap().starts_with(STAGED_PREFIX));
        assert_eq!(path.extension().unwrap(), "png");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), MAX_INLINE_IMAGE_BYTES);
        assert!(is_staged(&path, dir.path()));
        let over = png(MAX_INLINE_IMAGE_BYTES as usize + 1);
        let e = stage_image(&over, dir.path(), MAX_INLINE_IMAGE_BYTES).unwrap_err();
        assert!(e.to_string().contains("limit"), "{e}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "a refused image leaves no file");
        // The staged image at the limit is delivered inline, not as a link.
        let caps = PromptCaps { image: true, embedded_context: false };
        let b = build_prompt_blocks("", std::slice::from_ref(&path), caps, &mut |_| {});
        assert_eq!(kinds(&b), ["image", "text"]);
        assert!(stage_image(b"hello", dir.path(), 100).is_err());
        assert_eq!(image_extension(b"GIF89a"), Some(".gif"));
        assert_eq!(image_extension(b"RIFF1234WEBP"), Some(".webp"));
        assert_eq!(image_extension(&[0xff, 0xd8, 0xff]), Some(".jpg"));
        assert_eq!(image_extension(b"\x89PNG"), None);
    }

    #[test]
    fn only_staged_images_are_held() {
        let dir = tempfile::tempdir().unwrap();
        let staged = stage_image(b"GIF89a", dir.path(), 100).unwrap();
        let mine = dir.path().join("image-mine.txt");
        std::fs::write(&mine, b"x").unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let outside = stage_image(b"GIF89a", elsewhere.path(), 100).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        for p in [&staged, &mine, &outside] {
            std::fs::File::options().append(true).open(p).unwrap().set_modified(old).unwrap();
        }
        assert!(!is_staged(&mine, dir.path()) && !is_staged(&outside, dir.path()));
        hold_staged(&[staged.clone(), mine.clone(), outside.clone()], dir.path());
        let mtime = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap();
        assert!(mtime(&staged) > old);
        assert_eq!(mtime(&mine), old);
        assert_eq!(mtime(&outside), old);
    }

    #[test]
    fn mime_guesses() {
        assert_eq!(mime_for(Path::new("a.JSON")), Some("application/json"));
        assert_eq!(mime_for(Path::new("a.txt")), Some("text/plain"));
        assert_eq!(mime_for(Path::new("a.unknownext")), None);
        assert!(is_image(Path::new("x.WebP")));
        assert!(!is_image(Path::new("x.svg")));
        assert_eq!(
            attachment_paths(&[PathBuf::from("/a/b.rs")]),
            vec!["/a/b.rs"]
        );
    }
}
