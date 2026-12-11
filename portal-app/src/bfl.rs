use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use ureq::http::Uri;

use crate::generation::MediaKind;
use crate::media_library::MediaLibrary;
use crate::paths::PortalPaths;
use crate::storage::{JobStatus, MediaAsset, NexusStore};
use crate::studio::{SceneDraft, StudioFormat, StudioRender, reference_assets};
use crate::worker_contract::{ArtifactContent, OutputArtifact};

const API: &str = "https://api.bfl.ai/v1";
const MB: u64 = 1_000_000;

#[derive(Deserialize)]
struct Submission {
    id: String,
    polling_url: String,
    cost: Option<f64>,
}

#[derive(Deserialize)]
struct PollResponse {
    status: String,
    cost: Option<f64>,
    result: Option<Value>,
}

fn client() -> ureq::Agent {
    // The custom x-key header must never be forwarded to a redirected host.
    // Handling HTTP status ourselves lets us read BFL's terminal JSON on 503.
    ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(90)))
        .build()
        .into()
}

fn bfl_url(url: &str, delivery: bool) -> bool {
    let Ok(uri) = url.parse::<Uri>() else {
        return false;
    };
    let Some(authority) = uri.authority() else {
        return false;
    };
    let host = authority.host().to_ascii_lowercase();
    let prefix = if delivery { "delivery." } else { "api." };
    let trusted = host == format!("{prefix}bfl.ai")
        || (host.starts_with(prefix) && host.ends_with(".bfl.ai"));
    uri.scheme_str() == Some("https")
        && (authority.port_u16().is_none() || authority.port_u16() == Some(443))
        && !authority.as_str().contains('@')
        && trusted
        && (delivery || uri.path() == "/v1/get_result")
}

fn load_reference(path: &Path, asset: &MediaAsset, budget: &mut u64) -> Result<String, String> {
    let size_limit = if asset.kind == MediaKind::Video {
        50 * MB
    } else {
        20 * MB
    };
    let max = size_limit.min(*budget);
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|_| "Could not open a selected reference file.")?
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read a selected reference file.")?;
    if bytes.is_empty() || bytes.len() as u64 > max {
        return Err(format!(
            "Reference '{}' is empty or exceeds the remaining upload limit of {} MB.",
            asset.label.as_deref().unwrap_or(&asset.id),
            max / MB,
        ));
    }
    *budget -= bytes.len() as u64;
    let mime =
        match asset.kind {
            MediaKind::Image if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => "image/png",
            MediaKind::Image if bytes.starts_with(&[0xff, 0xd8, 0xff]) => "image/jpeg",
            MediaKind::Image if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") => {
                "image/webp"
            }
            MediaKind::Video if bytes.get(4..8) == Some(b"ftyp") => "video/mp4",
            MediaKind::Audio if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") => {
                "audio/wav"
            }
            MediaKind::Audio
                if bytes.starts_with(b"ID3")
                    || bytes
                        .get(..2)
                        .is_some_and(|h| h[0] == 0xff && h[1] & 0xe0 == 0xe0) =>
            {
                "audio/mpeg"
            }
            _ => return Err(
                "Use PNG, JPEG or WebP images, MP4 video, and WAV or MP3 audio as FLUX references."
                    .into(),
            ),
        };
    // A data URI preserves the actual format. In particular BFL otherwise
    // treats raw base64 audio as WAV, even for an imported MP3.
    Ok(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
}

fn request_body(draft: &SceneDraft, assets: &[MediaAsset], files: Vec<String>) -> Value {
    let mut request = json!({
        "prompt": draft.prompt,
        "mode": if draft.quality { "quality" } else { "fast" },
        "aspect_ratio": draft.aspect_ratio,
    });
    if draft.format == StudioFormat::Image {
        request["output_format"] = json!("png");
        request["resolution"] = json!("1MP");
        if !files.is_empty() {
            request["images"] = json!(files);
        }
    } else {
        request["duration"] = json!(draft.seconds);
        request["resolution"] = json!("hd");
        if draft.format == StudioFormat::Animate {
            request["start_frame"] = json!(files.into_iter().next());
        } else if !files.is_empty() {
            request["references"] = Value::Array(
                assets
                    .iter()
                    .zip(files)
                    .map(|(asset, data)| json!({"type": asset.kind.to_string(), "base64": data}))
                    .collect(),
            );
        }
    }
    request
}

fn submit(
    agent: &ureq::Agent,
    paths: &PortalPaths,
    store: &NexusStore,
    render: &StudioRender,
    key: &str,
) -> Result<Submission, String> {
    let assets = reference_assets(store, &render.draft.reference_ids)?;
    render.draft.validate_render(&assets)?;
    // Base64 and the JSON request are held in memory. An aggregate budget
    // permits mixed references and keeps a desktop render bounded.
    let mut budget = 100 * MB;
    let files = assets
        .iter()
        .map(|asset| {
            let path = paths.absolute_media_path(&asset.relative_path)?;
            load_reference(&path, asset, &mut budget)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let request = request_body(&render.draft, &assets, files);
    let mut response = agent
        .post(format!("{API}/{}", render.draft.format.model()))
        .header("x-key", key)
        .send_json(request)
        .map_err(
            |_| "Submission connection failed. Check BFL before sending the same render again.",
        )?;
    let status = response.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            401 | 403 => "FLUX rejected the API key or this account lacks model access.".into(),
            402 => "FLUX reported insufficient credits.".into(),
            422 => "FLUX rejected the prompt, render settings, or reference media.".into(),
            429 => "FLUX is at its request limit. Try again later.".into(),
            status => {
                format!("FLUX submission returned HTTP {status}. Check BFL before resubmitting.")
            }
        });
    }
    let submission: Submission = response
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_json()
        .map_err(|_| "FLUX accepted the request but returned no usable task details.")?;
    if submission.id.is_empty() || !bfl_url(&submission.polling_url, false) {
        return Err("FLUX returned an invalid polling URL or task ID.".into());
    }
    Ok(submission)
}

/// Run on a standard thread. Once the remote ID and polling URL are saved,
/// recovery can go straight to polling without making another paid POST.
pub fn run(
    store: &NexusStore,
    paths: &PortalPaths,
    render: &StudioRender,
    key: &str,
    notify: impl Fn(),
) -> Result<(), String> {
    let job = &render.job_id;
    if let Some(asset) = store.studio_job_asset(job)? {
        store.update_job(job, JobStatus::Completed, None, Some(&asset.id), None)?;
        return Ok(());
    }

    let agent = client();
    let polling_url = match &render.polling_url {
        Some(url) => url.clone(),
        None => {
            store.update_job(job, JobStatus::Preparing, None, None, None)?;
            notify();
            let subscription = match submit(&agent, paths, store, render, key) {
                Ok(subscription) => subscription,
                Err(error) => {
                    store.update_job(job, JobStatus::Failed, None, None, Some(&error))?;
                    return Err(error);
                }
            };
            store.record_studio_submission(
                job,
                &subscription.id,
                &subscription.polling_url,
                subscription.cost,
            )?;
            notify();
            subscription.polling_url
        }
    };
    if !bfl_url(&polling_url, false) {
        return Err("The saved FLUX polling URL is invalid.".into());
    }

    store.update_job(job, JobStatus::Running, None, None, None)?;
    notify();
    let deadline = Instant::now() + Duration::from_secs(30 * 60);
    let mut transient_failures = 0;
    while Instant::now() < deadline {
        let response = agent.get(&polling_url).header("x-key", key).call();
        let polled = match response {
            Ok(mut response) => {
                let status = response.status().as_u16();
                if (200..300).contains(&status) || status == 503 {
                    response
                        .body_mut()
                        .with_config()
                        .limit(256 * 1024)
                        .read_json::<PollResponse>()
                        .ok()
                } else if status == 401 || status == 403 {
                    return pause(
                        store,
                        job,
                        JobStatus::Running,
                        "FLUX rejected the polling key. Check Studio APIs and resume.",
                    );
                } else {
                    None
                }
            }
            Err(_) => None,
        };
        let Some(polled) = polled else {
            transient_failures += 1;
            if transient_failures == 5 {
                return pause(
                    store,
                    job,
                    JobStatus::Running,
                    "FLUX polling paused after repeated connection or response errors. Resume to check the same task.",
                );
            }
            thread::sleep(Duration::from_secs(4 * transient_failures));
            continue;
        };
        transient_failures = 0;

        match polled.status.as_str() {
            "Pending" | "Reasoning" | "Generating" => thread::sleep(Duration::from_secs(3)),
            "Ready" => {
                if let Some(credits) = polled.cost {
                    store.update_studio_credits(job, credits)?;
                }
                let sample = polled
                    .result
                    .as_ref()
                    .and_then(|result| result["sample"].as_str());
                let Some(url) = sample.filter(|url| bfl_url(url, true)) else {
                    return pause(
                        store,
                        job,
                        JobStatus::Downloading,
                        "FLUX returned no trusted delivery URL.",
                    );
                };
                store.update_job(job, JobStatus::Downloading, None, None, None)?;
                notify();
                let (kind, mime) = if render.draft.format == StudioFormat::Image {
                    ("image", "image/png")
                } else {
                    ("video", "video/mp4")
                };
                let artifact = OutputArtifact {
                    kind: kind.into(),
                    mime_type: Some(mime.into()),
                    filename: None,
                    content: ArtifactContent::DownloadUrl { url: url.into() },
                };
                let library = MediaLibrary::new(paths.clone(), store.clone());
                match library.receive_studio_artifact(&artifact, job, &render.draft) {
                    Ok(asset) => {
                        store.update_job(job, JobStatus::Completed, None, Some(&asset.id), None)?;
                        return Ok(());
                    }
                    Err(error) => return pause(store, job, JobStatus::Downloading, &error),
                }
            }
            status => {
                let error = match status {
                    "Request Moderated" | "Content Moderated" => "FLUX moderated this render.",
                    "Task not found" => "FLUX could not find this task. It may have expired.",
                    "Error" | "No Card Generated" => "FLUX could not generate this media.",
                    _ => {
                        return pause(
                            store,
                            job,
                            JobStatus::Running,
                            "FLUX returned an unknown task state. Resume to check again.",
                        );
                    }
                };
                store.update_job(job, JobStatus::Failed, None, None, Some(error))?;
                return Err(error.into());
            }
        }
    }
    pause(
        store,
        job,
        JobStatus::Running,
        "FLUX is still processing. Resume to check the same task.",
    )
}

fn pause(store: &NexusStore, job: &str, status: JobStatus, error: &str) -> Result<(), String> {
    store.update_job(job, status, None, None, Some(error))?;
    Err(error.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_hosts_before_sending_keys_or_fetching_media() {
        assert!(bfl_url("https://api.eu.bfl.ai/v1/get_result?id=abc", false));
        assert!(bfl_url(
            "https://delivery.cluster-3.bfl.ai/output.mp4?token=redacted",
            true
        ));
        assert!(!bfl_url(
            "https://api.eu.bfl.ai.bad.test/v1/get_result",
            false
        ));
        assert!(!bfl_url(
            "https://api.eu.bfl.ai@bad.test/v1/get_result",
            false
        ));
        assert!(!bfl_url("https://api.eu.bfl.ai:444/v1/get_result", false));
        assert!(!bfl_url("https://api.eu.bfl.ai/v1/create", false));
        assert!(!bfl_url("https://localhost/output.mp4", true));
    }

    #[test]
    fn animation_uses_an_opening_frame_instead_of_omni_references() {
        let draft = SceneDraft {
            format: StudioFormat::Animate,
            prompt: "Animate.".into(),
            ..SceneDraft::default()
        };
        let body = request_body(&draft, &[], vec!["encoded-image".into()]);
        assert_eq!(body["start_frame"], "encoded-image");
        assert_eq!(body["duration"], 6);
        assert!(body.get("references").is_none());
    }
}
