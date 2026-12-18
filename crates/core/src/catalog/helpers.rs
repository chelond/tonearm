//! Optional media utilities. Resolve absolute paths once, including desktop
//! sessions where ~/.local/bin is missing from PATH. Never run via a shell.
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

fn find(name: &str) -> Option<PathBuf> {
    let program = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let paths = std::env::var_os("PATH").unwrap_or_default();
    let user_bin = directories::BaseDirs::new().map(|d| d.home_dir().join(".local/bin"));
    std::env::split_paths(&paths)
        .chain(user_bin)
        .filter(|p| p.is_absolute())
        .map(|dir| dir.join(&program))
        .find(|path| {
            if !path.is_file() {
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                path.metadata()
                    .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
            }
            #[cfg(not(unix))]
            {
                true
            }
        })
}

pub fn ffmpeg() -> Option<&'static Path> {
    static BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BIN.get_or_init(|| find("ffmpeg")).as_deref()
}
pub fn ffprobe() -> Option<&'static Path> {
    static BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BIN.get_or_init(|| find("ffprobe")).as_deref()
}
pub fn resolver() -> Option<&'static Path> {
    static BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BIN.get_or_init(|| find("yt-dlp")).as_deref()
}
pub fn node() -> Option<&'static Path> {
    static BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BIN.get_or_init(|| find("node")).as_deref()
}
pub fn can_stream_music() -> bool {
    resolver().is_some() && ffmpeg().is_some()
}
