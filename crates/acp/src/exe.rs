//! The running `axel` binary, for starting it again.
use std::path::{Path, PathBuf};

/// Linux's mark on `/proc/self/exe` once the file a process runs from is gone.
const DELETED: &str = " (deleted)";

/// The path to start this binary again by. A reinstall or rebuild replaces
/// the file a long-running process started from (`just install`, `cargo
/// build`), and Linux then reports `<path> (deleted)`, a file that does not
/// exist. The path itself then holds the new build, which is what to start;
/// with nothing there either, `axel` from `PATH`.
pub fn self_exe() -> std::io::Result<PathBuf> {
    Ok(live(std::env::current_exe()?, Path::exists))
}

fn live(exe: PathBuf, exists: impl Fn(&Path) -> bool) -> PathBuf {
    let Some(path) = exe.to_str().and_then(|s| s.strip_suffix(DELETED)).filter(|_| !exists(&exe)) else {
        return exe;
    };
    let path = PathBuf::from(path);
    if exists(&path) { path } else { PathBuf::from("axel") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_binary_is_started_from_its_path_again() {
        let only = |there: &'static [&'static str]| move |p: &Path| there.iter().any(|t| Path::new(t) == p);
        let bin = PathBuf::from("/home/u/.local/bin/axel");
        assert_eq!(live(bin.clone(), only(&["/home/u/.local/bin/axel"])), bin, "running from the file: as it is");
        let gone = PathBuf::from("/home/u/.local/bin/axel (deleted)");
        assert_eq!(live(gone.clone(), only(&["/home/u/.local/bin/axel"])), bin, "replaced: the new build at the same path");
        assert_eq!(live(gone, only(&[])), PathBuf::from("axel"), "uninstalled: PATH's");
        let named = PathBuf::from("/opt/x (deleted)");
        assert_eq!(live(named.clone(), only(&["/opt/x (deleted)"])), named, "a file really named so is left alone");
    }
}
