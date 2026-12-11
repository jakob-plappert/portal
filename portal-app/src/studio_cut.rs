use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Deserialize;
use uuid::Uuid;

use crate::media_library::MediaLibrary;
use crate::paths::PortalPaths;
use crate::storage::{MediaAsset, NexusStore};
use crate::studio::CutInput;

pub const MAX_CLIPS: usize = 24;

/// Clip order comes from the user's saved cut. Re-encoding each segment to a
/// common format lets the final concat preserve audio across mixed sources.
pub fn export(
    cut: &[CutInput],
    aspect_index: i32,
    label: String,
    paths: PortalPaths,
    store: NexusStore,
) -> Result<MediaAsset, String> {
    if cut.is_empty() || cut.len() > MAX_CLIPS {
        return Err(format!("Add 1–{MAX_CLIPS} clips before exporting."));
    }
    let (width, height) = match aspect_index {
        0 => (1280, 720),
        1 => (720, 1280),
        2 => (720, 720),
        _ => return Err("Choose a supported export aspect ratio.".into()),
    };
    let staging = paths.temp_dir().join(Uuid::new_v4().to_string());
    fs::create_dir(&staging).map_err(|error| format!("Could not stage the cut: {error}"))?;
    let result = encode_cut(cut, width, height, &staging).and_then(|()| {
        MediaLibrary::new(paths, store).register_cut_export(&staging.join("export.mp4"), label)
    });
    let _ = fs::remove_dir_all(staging);
    result
}

fn encode_cut(cut: &[CutInput], width: u32, height: u32, staging: &Path) -> Result<(), String> {
    let video_filter = format!(
        "scale={width}:{height}:force_original_aspect_ratio=decrease:force_divisible_by=2,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=24,format=yuv420p"
    );
    let mut manifest = String::new();
    for (index, clip) in cut.iter().enumerate() {
        if !clip.start.is_finite()
            || clip.start < 0.0
            || clip
                .end
                .is_some_and(|end| !end.is_finite() || end <= clip.start)
        {
            return Err("Clip endpoints must be finite and the end must follow the start.".into());
        }
        let source = probe_clip(&clip.path, index + 1)?;
        if clip.start >= source.duration {
            return Err(format!(
                "The trim of clip {} starts after its last frame.",
                index + 1
            ));
        }
        let mut command = Command::new("ffmpeg");
        command
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-ss"])
            .arg(clip.start.to_string())
            .args([
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                CLIP_FORMATS,
                "-i",
            ])
            .arg(&clip.path);
        if !source.has_audio {
            command.args([
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
                "-map",
                "1:a:0",
            ]);
        } else {
            // Pad a short or missing tail of an audio track so -shortest
            // follows the video length for silent and sound clips alike.
            command.args(["-map", "0:a:0", "-af", "apad"]);
        }
        if let Some(end) = clip.end {
            command.arg("-t").arg((end - clip.start).to_string());
        }
        let name = format!("clip-{index}.mp4");
        command
            .args([
                "-map",
                "0:v:0",
                "-vf",
                &video_filter,
                "-c:v",
                "libx264",
                "-preset",
                "fast",
                "-crf",
                "20",
                "-c:a",
                "aac",
                "-ar",
                "48000",
                "-ac",
                "2",
                "-shortest",
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
            ])
            .arg(staging.join(&name));
        run_ffmpeg(command, &format!("Could not cut clip {}.", index + 1))?;
        // Only generated names go into the concat manifest. Imported paths
        // are passed as separate process arguments and never parsed as code.
        manifest.push_str(&format!("file '{name}'\n"));
    }
    fs::write(staging.join("clips.txt"), manifest)
        .map_err(|error| format!("Could not stage cut order: {error}"))?;
    let mut command = Command::new("ffmpeg");
    command.current_dir(staging).args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-f",
        "concat",
        "-safe",
        "1",
        "-protocol_whitelist",
        "file",
        "-i",
        "clips.txt",
        "-c",
        "copy",
        "-movflags",
        "+faststart",
        "export.mp4",
    ]);
    run_ffmpeg(command, "Could not join the clips.")
}

// Fixed demuxers keep playlist files and other indirection out of the editor.
// They cover FLUX MP4 plus the common local MOV, Matroska and WebM containers.
const CLIP_FORMATS: &str = "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm";

struct ClipProbe {
    duration: f64,
    has_audio: bool,
}

#[derive(Deserialize)]
struct ProbeResult {
    streams: Vec<ProbeStream>,
    format: ProbeFormat,
}

#[derive(Deserialize)]
struct ProbeStream {
    codec_type: Option<String>,
}

#[derive(Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
}

fn probe_clip(path: &Path, number: usize) -> Result<ClipProbe, String> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            CLIP_FORMATS,
            "-show_entries",
            "stream=codec_type:format=duration",
            "-of",
            "json",
            "-i",
        ])
        .arg(path)
        .output()
        .map_err(|_| "Install FFmpeg and ffprobe to export local cuts.")?;
    let error = || format!("Could not read video clip {number}. Use MP4, MOV, Matroska, or WebM.");
    if !output.status.success() {
        return Err(error());
    }
    let probe: ProbeResult = serde_json::from_slice(&output.stdout).map_err(|_| error())?;
    let has_stream = |kind: &str| {
        probe
            .streams
            .iter()
            .any(|stream| stream.codec_type.as_deref() == Some(kind))
    };
    let duration = probe
        .format
        .duration
        .as_deref()
        .and_then(|duration| duration.parse::<f64>().ok());
    let Some(duration) =
        duration.filter(|duration| duration.is_finite() && *duration > 0.0 && has_stream("video"))
    else {
        return Err(error());
    };
    Ok(ClipProbe {
        duration,
        has_audio: has_stream("audio"),
    })
}

fn run_ffmpeg(mut command: Command, failure: &str) -> Result<(), String> {
    let output = command
        .stdout(Stdio::null())
        .output()
        .map_err(|_| "Install FFmpeg and ffprobe to export local cuts.")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "{failure} {}",
            stderr.trim().chars().take(280).collect::<String>()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::MediaKind;

    #[test]
    fn trims_and_joins_mixed_sources_with_a_usable_audio_track() {
        // Most contributor environments can test the app without FFmpeg.
        // When the exporter is installed, exercise real decoding and concat.
        if !["ffmpeg", "ffprobe"].iter().all(|tool| {
            Command::new(tool)
                .arg("-version")
                .output()
                .is_ok_and(|result| result.status.success())
        }) {
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let paths = PortalPaths::new(folder.path());
        paths.initialize().unwrap();
        let store = NexusStore::open(paths.database_path()).unwrap();
        let mut clips = Vec::new();
        for (index, color) in ["red", "blue"].into_iter().enumerate() {
            let path = folder.path().join(format!("reference-{index}.mp4"));
            let mut command = Command::new("ffmpeg");
            command
                .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i"])
                .arg(format!("color={color}:size=80x48:rate=24:duration=1"));
            if index == 1 {
                command.args(["-f", "lavfi", "-i", "sine=frequency=440:duration=1"]);
            }
            command
                .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
                .arg(&path);
            run_ffmpeg(command, "Could not create fixture.").unwrap();
            clips.push(CutInput {
                path,
                start: 0.25,
                end: Some(0.75),
            });
        }

        let asset = export(
            &clips,
            2,
            "Fixture cut".into(),
            paths.clone(),
            store.clone(),
        )
        .unwrap();
        let probe =
            probe_clip(&paths.absolute_media_path(&asset.relative_path).unwrap(), 1).unwrap();
        assert_eq!(asset.kind, MediaKind::Video);
        assert!(probe.has_audio);
        assert!(
            (probe.duration - 1.0).abs() < 0.16,
            "duration was {}",
            probe.duration
        );
        assert_eq!(
            store
                .media_asset(&asset.id)
                .unwrap()
                .unwrap()
                .label
                .as_deref(),
            Some("Fixture cut")
        );
    }
}
