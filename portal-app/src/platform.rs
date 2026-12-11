use std::path::Path;
use std::process::Command;

/// Ask the operating system's normal file manager to show a local directory.
/// The language model is not involved and receives no filesystem access; this
/// runs only after the human presses the corresponding UI button.
pub fn open_folder(path: &Path) -> Result<(), String> {
    if !path.is_dir() {
        return Err(format!("Data folder '{}' does not exist.", path.display()));
    }
    let mut command = folder_command(path);
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Could not open '{}': {error}", path.display()))
}

/// Use the system's file association for video playback and opening an asset
/// in an external editor. The path has already been resolved by MediaLibrary.
pub fn open_media(path: &Path) -> Result<(), String> {
    // Legacy imports can carry arbitrary extensions. Opening through the
    // desktop's file association is reserved for recognized media formats.
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    if !matches!(
        extension.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "gif"
            | "avif"
            | "tiff"
            | "bmp"
            | "mp4"
            | "mov"
            | "mkv"
            | "webm"
            | "m4v"
            | "mp3"
            | "wav"
            | "flac"
            | "m4a"
            | "ogg"
            | "opus"
            | "aac"
    ) {
        return Err("The file extension is not supported for media playback.".into());
    }
    if !path.is_file() {
        return Err("The local media file is missing.".into());
    }
    folder_command(path)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Could not open media: {error}"))
}

#[cfg(target_os = "linux")]
fn folder_command(path: &Path) -> Command {
    let mut command = Command::new("xdg-open");
    command.arg(path);
    command
}

#[cfg(target_os = "macos")]
fn folder_command(path: &Path) -> Command {
    let mut command = Command::new("open");
    command.arg(path);
    command
}

#[cfg(target_os = "windows")]
fn folder_command(path: &Path) -> Command {
    let mut command = Command::new("explorer");
    command.arg(path);
    command
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn folder_command(_path: &Path) -> Command {
    Command::new("xdg-open")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_folder_is_rejected_before_launching_a_program() {
        let directory = tempfile::tempdir().expect("temporary directory should exist");
        let error = open_folder(&directory.path().join("missing"))
            .expect_err("missing directory must not launch the file manager");
        assert!(error.contains("does not exist"));
    }
}
