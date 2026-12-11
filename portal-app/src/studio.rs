use std::collections::HashSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::generation::{GenerationMode, MediaKind};
use crate::storage::MediaAsset;

pub const MAX_REFERENCES: usize = 8;
pub const ASPECT_RATIOS: [&str; 4] = ["auto", "16:9", "9:16", "1:1"];

/// An empty project and shot zero identify the general workbench. A shot
/// number is only stable together with its existing Home project folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StudioScope {
    pub project_folder: String,
    pub shot_number: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StudioFormat {
    #[default]
    Image,
    Video,
    Animate,
}

impl StudioFormat {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Video,
            2 => Self::Animate,
            _ => Self::Image,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::Image => 0,
            Self::Video => 1,
            Self::Animate => 2,
        }
    }

    pub fn model(self) -> &'static str {
        match self {
            Self::Image => "flux-3.1-image",
            Self::Video | Self::Animate => "flux-3.1-video",
        }
    }

    pub fn max_references(self) -> usize {
        match self {
            Self::Animate => 1,
            _ => MAX_REFERENCES,
        }
    }

    pub fn accepts(self, kind: MediaKind) -> bool {
        self == Self::Video || kind == MediaKind::Image
    }

    pub fn generation_mode(self, assets: &[MediaAsset]) -> GenerationMode {
        match self {
            Self::Image if assets.is_empty() => GenerationMode::TextToImage,
            Self::Image => GenerationMode::ImageToImage,
            Self::Animate => GenerationMode::ImageToVideo,
            Self::Video if assets.iter().any(|asset| asset.kind == MediaKind::Video) => {
                GenerationMode::VideoToVideo
            }
            Self::Video if assets.iter().any(|asset| asset.kind == MediaKind::Image) => {
                GenerationMode::ImageToVideo
            }
            Self::Video => GenerationMode::TextToVideo,
        }
    }
}

/// The editor and the jobs both use this compact, serializable draft. A job
/// stores a copy so that editing a scene leaves earlier takes reproducible.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SceneDraft {
    pub title: String,
    pub brief: String,
    pub prompt: String,
    pub format: StudioFormat,
    pub aspect_ratio: String,
    pub seconds: u32,
    pub quality: bool,
    pub reference_ids: Vec<String>,
}

impl Default for SceneDraft {
    fn default() -> Self {
        Self {
            title: String::new(),
            brief: String::new(),
            prompt: String::new(),
            format: StudioFormat::Image,
            aspect_ratio: String::from("auto"),
            seconds: 6,
            quality: false,
            reference_ids: Vec::new(),
        }
    }
}

impl SceneDraft {
    pub fn validate(&self) -> Result<(), String> {
        if self.title.trim().is_empty() || self.title.chars().count() > 120 {
            return Err("Enter a scene title of up to 120 characters.".into());
        }
        if self.brief.chars().count() > 6_000 || self.prompt.chars().count() > 6_000 {
            return Err("The brief and prompt each allow up to 6,000 characters.".into());
        }
        if !ASPECT_RATIOS.contains(&self.aspect_ratio.as_str()) || !(5..=20).contains(&self.seconds)
        {
            return Err("Choose a supported aspect ratio and a duration of 5–20 seconds.".into());
        }
        if self.reference_ids.len() > self.format.max_references()
            || self.reference_ids.iter().collect::<HashSet<_>>().len() != self.reference_ids.len()
        {
            return Err("Remove duplicate or excess references for this format.".into());
        }
        Ok(())
    }

    pub fn validate_render(&self, assets: &[MediaAsset]) -> Result<(), String> {
        self.validate()?;
        if self.prompt.trim().is_empty() {
            return Err("Write a FLUX prompt or plan a scene before rendering.".into());
        }
        if self.format == StudioFormat::Animate && assets.len() != 1 {
            return Err("Select one image as the opening frame.".into());
        }
        if assets.iter().any(|asset| !self.format.accepts(asset.kind)) {
            return Err("Remove references that are incompatible with this format.".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct StudioScene {
    pub id: String,
    pub draft: SceneDraft,
}

#[derive(Debug, Clone)]
pub struct StudioRender {
    pub job_id: String,
    pub scene_id: String,
    pub draft: SceneDraft,
    pub polling_url: Option<String>,
    pub credits: Option<f64>,
}

/// Resolving IDs through SQLite keeps remote model output and Slint strings
/// from turning into arbitrary filesystem paths. The caller owns the returned
/// records, which can move to a background thread without a SQLite borrow.
pub fn reference_assets(
    store: &crate::storage::NexusStore,
    ids: &[String],
) -> Result<Vec<MediaAsset>, String> {
    ids.iter()
        .map(|id| {
            store
                .media_asset(id)?
                .ok_or_else(|| "A selected reference is no longer in the media library.".into())
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CutClip {
    pub asset_id: String,
    pub start: f64,
    pub end: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StudioCut {
    pub clips: Vec<CutClip>,
    pub aspect_index: i32,
}

/// FFmpeg receives an owned, already resolved path and numeric trim range for
/// each clip. Neither the cut API nor the LLM accepts a command string.
pub struct CutInput {
    pub path: PathBuf,
    pub start: f64,
    pub end: Option<f64>,
}
