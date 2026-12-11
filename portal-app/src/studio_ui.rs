use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread;

use slint::{ComponentHandle, Image, ModelRc, VecModel};
use uuid::Uuid;

use crate::app_state::AppState;
use crate::generation::MediaKind;
use crate::media_library::MediaLibrary;
use crate::paths::PortalPaths;
use crate::scene_planner::PlanRequest;
use crate::settings::StudioCredential::{BlackForestLabs, OpenAi};
use crate::storage::{JobStatus, MediaAsset, NexusStore};
use crate::studio::{
    ASPECT_RATIOS, CutClip, CutInput, SceneDraft, StudioCut, StudioFormat, StudioRender,
    StudioScene, StudioScope, reference_assets,
};
use crate::{MainWindow, StudioAssetItem, StudioItem, StudioState, StudioTakeItem};

#[derive(Default)]
struct StudioSession {
    scope: Option<StudioScope>,
    references: Vec<String>,
    // The session is on Slint's thread. Only this set is shared with render
    // threads so Resume cannot start a second poller for the same local job.
    active_renders: Arc<Mutex<HashSet<String>>>,
}

pub fn setup(window: &MainWindow, state: Rc<RefCell<AppState>>) -> Result<(), String> {
    let session = Rc::new(RefCell::new(StudioSession::default()));
    setup_storyboard(window, state.clone(), session.clone());
    setup_rendering(window, state.clone(), session.clone());
    setup_assets(window, state.clone(), session.clone());
    setup_cut(window, state.clone(), session.clone());
    setup_settings(window, state.clone(), session.clone());
    enter(window, &state.borrow(), &session)?;
    resume_pending(window, &state.borrow(), &session)?;
    Ok(())
}

fn setup_storyboard(
    window: &MainWindow,
    state: Rc<RefCell<AppState>>,
    session: Rc<RefCell<StudioSession>>,
) {
    // Slint owns these callback closures. Capture a Weak window handle so the
    // closures can update the view without keeping a closed window alive.
    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    window.global::<StudioState>().on_enter(move || {
        if let Some(window) = weak.upgrade() {
            report(&window, enter(&window, &app.borrow(), &workspace));
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    window.global::<StudioState>().on_new_scene(move || {
        if let Some(window) = weak.upgrade() {
            let view = window.global::<StudioState>();
            let title = if scope(&workspace).shot_number > 0 {
                window.get_current_shot_title().to_string()
            } else {
                String::new()
            };
            apply_scene(
                &window,
                &app.borrow().nexus_store,
                &workspace,
                StudioScene {
                    id: String::new(),
                    draft: SceneDraft {
                        title,
                        brief: view.get_shot_brief().to_string(),
                        ..SceneDraft::default()
                    },
                },
            );
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    window.global::<StudioState>().on_refresh_board(move || {
        if let Some(window) = weak.upgrade() {
            let app = app.borrow();
            report(
                &window,
                refresh_board(&window, &app.nexus_store, &scope(&workspace)),
            );
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    window.global::<StudioState>().on_select_scene(move |id| {
        if let Some(window) = weak.upgrade() {
            let app = app.borrow();
            let result = app
                .nexus_store
                .studio_scenes(&scope(&workspace))
                .and_then(|scenes| {
                    let scene = scenes
                        .into_iter()
                        .find(|scene| scene.id == id.as_str())
                        .ok_or("Scene not found in this storyboard.")?;
                    apply_scene(&window, &app.nexus_store, &workspace, scene);
                    Ok(())
                });
            report(&window, result);
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    window.global::<StudioState>().on_save_scene(move || {
        if let Some(window) = weak.upgrade() {
            let store = app.borrow().nexus_store.clone();
            let result = save_scene(&window, &store, &workspace).map(|_| {
                window
                    .global::<StudioState>()
                    .set_status("Scene saved.".into());
            });
            report(&window, result);
        }
    });

    let weak = window.as_weak();
    window.global::<StudioState>().on_plan(move || {
        if let Some(window) = weak.upgrade() {
            report(&window, start_plan(&window, &state.borrow(), &session));
        }
    });
}

fn enter(
    window: &MainWindow,
    app: &AppState,
    session: &RefCell<StudioSession>,
) -> Result<(), String> {
    let view = window.global::<StudioState>();
    let level = view.get_scope_level();
    let project = app.current_project.as_ref().filter(|_| level != 2);
    let selected_number = u32::try_from(window.get_current_shot_number()).unwrap_or_default();
    let shot = app
        .shots
        .iter()
        .find(|shot| level == 0 && shot.number == selected_number);
    let next_scope = StudioScope {
        project_folder: project
            .map(|project| project.folder_name.clone())
            .unwrap_or_default(),
        shot_number: shot.map(|shot| shot.number).unwrap_or_default(),
    };
    if session.borrow().scope.as_ref() != Some(&next_scope) {
        let label = match (project, shot) {
            (Some(project), Some(shot)) => format!(
                "{}  /  Shot {:04} · {}",
                project.name, shot.number, shot.title
            ),
            (Some(project), None) => project.name.clone(),
            (None, _) => "Workbench".into(),
        };
        let scenes = app.nexus_store.studio_scenes(&next_scope)?;
        let cut = app.nexus_store.studio_cut(&next_scope)?;
        view.set_scope_label(label.into());
        view.set_shot_brief(
            shot.map(|shot| shot.brief.as_str())
                .unwrap_or_default()
                .into(),
        );
        view.set_clip_index(-1);
        view.set_cut_aspect(cut.aspect_index);
        session.borrow_mut().scope = Some(next_scope.clone());
        let initial_scene = scenes.into_iter().next().unwrap_or_else(|| StudioScene {
            id: String::new(),
            draft: SceneDraft {
                title: shot.map(|shot| shot.title.clone()).unwrap_or_default(),
                brief: view.get_shot_brief().to_string(),
                ..SceneDraft::default()
            },
        });
        apply_scene(window, &app.nexus_store, session, initial_scene);
        refresh_cut(window, &app.nexus_store, &cut)?;
    }
    refresh_board(window, &app.nexus_store, &next_scope)?;
    refresh_assets(
        window,
        &app.nexus_store,
        &view.get_asset_query(),
        view.get_asset_filter(),
    )
}

fn scope(session: &RefCell<StudioSession>) -> StudioScope {
    session.borrow().scope.clone().unwrap_or_default()
}

fn refresh_board(
    window: &MainWindow,
    store: &NexusStore,
    scope: &StudioScope,
) -> Result<(), String> {
    let scenes = store
        .studio_scenes(scope)?
        .into_iter()
        .enumerate()
        .map(|(index, scene)| {
            let kind = match scene.draft.format {
                StudioFormat::Image => "Image",
                StudioFormat::Video => "Video",
                StudioFormat::Animate => "Animation",
            };
            StudioItem {
                id: scene.id.into(),
                title: scene.draft.title.into(),
                detail: format!("{:02} · {kind}", index + 1).into(),
            }
        })
        .collect::<Vec<_>>();
    window
        .global::<StudioState>()
        .set_scenes(ModelRc::new(VecModel::from(scenes)));
    refresh_takes(window, store)
}

fn apply_scene(
    window: &MainWindow,
    store: &NexusStore,
    session: &RefCell<StudioSession>,
    scene: StudioScene,
) {
    let view = window.global::<StudioState>();
    let draft = scene.draft;
    session.borrow_mut().references = draft.reference_ids;
    view.set_scene_id(scene.id.into());
    view.set_scene_title(draft.title.into());
    view.set_brief(draft.brief.into());
    view.set_prompt(draft.prompt.into());
    view.set_format_index(draft.format.index());
    view.set_aspect_index(
        ASPECT_RATIOS
            .iter()
            .position(|ratio| *ratio == draft.aspect_ratio)
            .unwrap_or_default() as i32,
    );
    view.set_duration(draft.seconds.to_string().into());
    view.set_quality(i32::from(draft.quality));
    view.set_status("".into());
    report(window, refresh_references(window, store, session));
    report(window, refresh_takes(window, store));
}

fn draft_from_editor(
    window: &MainWindow,
    session: &RefCell<StudioSession>,
) -> Result<SceneDraft, String> {
    let view = window.global::<StudioState>();
    let format = StudioFormat::from_index(view.get_format_index());
    let seconds = if format == StudioFormat::Image {
        6
    } else {
        view.get_duration()
            .trim()
            .parse::<u32>()
            .map_err(|_| "Enter a whole clip duration between 5 and 20 seconds.")?
    };
    Ok(SceneDraft {
        title: view.get_scene_title().trim().into(),
        brief: view.get_brief().trim().into(),
        prompt: view.get_prompt().trim().into(),
        format,
        aspect_ratio: ASPECT_RATIOS
            .get(view.get_aspect_index() as usize)
            .unwrap_or(&"auto")
            .to_string(),
        seconds,
        quality: view.get_quality() == 1,
        reference_ids: session.borrow().references.clone(),
    })
}

fn save_scene(
    window: &MainWindow,
    store: &NexusStore,
    session: &RefCell<StudioSession>,
) -> Result<StudioScene, String> {
    let view = window.global::<StudioState>();
    let id = view.get_scene_id();
    let scene = StudioScene {
        id: if id.is_empty() {
            Uuid::new_v4().to_string()
        } else {
            id.to_string()
        },
        draft: draft_from_editor(window, session)?,
    };
    let scope = scope(session);
    store.save_studio_scenes(&scope, std::slice::from_ref(&scene))?;
    view.set_scene_id(scene.id.clone().into());
    refresh_board(window, store, &scope)?;
    Ok(scene)
}

fn start_plan(
    window: &MainWindow,
    app: &AppState,
    session: &RefCell<StudioSession>,
) -> Result<(), String> {
    let view = window.global::<StudioState>();
    if view.get_planning() {
        return Ok(());
    }
    let mut draft = draft_from_editor(window, session)?;
    if draft.brief.is_empty() {
        return Err("Describe the idea or the edit you want to plan.".into());
    }
    if draft.title.is_empty() {
        draft.title = "Scene plan".into();
    }
    draft.validate()?;
    let selected = reference_assets(&app.nexus_store, &draft.reference_ids)?;
    if selected
        .iter()
        .any(|asset| !draft.format.accepts(asset.kind))
    {
        return Err("Remove incompatible references before planning.".into());
    }
    if draft.format == StudioFormat::Animate && selected.len() != 1 {
        return Err("Choose an opening still before planning an animation.".into());
    }
    let key = OpenAi.required()?;
    let mut catalog = selected;
    catalog.extend(
        app.nexus_store
            .list_media_assets()?
            .into_iter()
            .filter(|asset| {
                draft.format.accepts(asset.kind) && !draft.reference_ids.contains(&asset.id)
            })
            .take(40),
    );
    let scope = scope(session);
    let request = PlanRequest {
        draft,
        count: (view.get_plan_count() + 1).clamp(1, 6) as usize,
        project_context: format!("{}\n{}", view.get_scope_label(), view.get_shot_brief()),
        storyboard: app.nexus_store.studio_scenes(&scope)?,
        catalog,
    };
    let weak = window.as_weak();
    let store = app.nexus_store.clone();
    let paths = app.paths.clone();
    let model = app.settings.studio_model.clone();
    view.set_planning(true);
    view.set_status("Planning scenes with OpenAI…".into());
    thread::spawn(move || {
        let result = crate::scene_planner::plan(request, &paths, &model, &key).and_then(|scenes| {
            store.save_studio_scenes(&scope, &scenes)?;
            Ok(scenes.len())
        });
        // The worker has no Slint handles or RefCell borrows. Upgrade the
        // weak handle on the UI event loop and hand it only the result.
        let _ = weak.upgrade_in_event_loop(move |window| {
            let view = window.global::<StudioState>();
            view.set_planning(false);
            match result {
                Ok(count) => {
                    view.invoke_refresh_board();
                    view.set_status(format!("Saved {count} planned scene(s) to the storyboard. Select a scene to review its prompt and references.").into());
                }
                Err(error) => view.set_status(error.into()),
            }
        });
    });
    Ok(())
}

fn setup_rendering(
    window: &MainWindow,
    state: Rc<RefCell<AppState>>,
    session: Rc<RefCell<StudioSession>>,
) {
    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    window.global::<StudioState>().on_render(move || {
        if let Some(window) = weak.upgrade() {
            let app = app.borrow();
            let result = (|| {
                let key = BlackForestLabs.required()?;
                let draft = draft_from_editor(&window, &workspace)?;
                let assets = reference_assets(&app.nexus_store, &draft.reference_ids)?;
                draft.validate_render(&assets)?;
                let scene = save_scene(&window, &app.nexus_store, &workspace)?;
                let render = app.nexus_store.create_studio_render(&scene, &assets)?;
                start_render(&window, &app, &workspace, render, key)?;
                window
                    .global::<StudioState>()
                    .set_status("Sending the render to Black Forest Labs…".into());
                refresh_takes(&window, &app.nexus_store)
            })();
            report(&window, result);
        }
    });

    let weak = window.as_weak();
    window.global::<StudioState>().on_resume(move |id| {
        if let Some(window) = weak.upgrade() {
            let app = state.borrow();
            let result = (|| {
                let key = BlackForestLabs.required()?;
                let render = app
                    .nexus_store
                    .studio_renders()?
                    .into_iter()
                    .find(|render| render.job_id == id.as_str() && render.polling_url.is_some())
                    .ok_or("No remote FLUX task to resume.")?;
                start_render(&window, &app, &session, render, key)
            })();
            report(&window, result);
        }
    });
}

fn is_pending(status: JobStatus) -> bool {
    !matches!(
        status,
        JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
    )
}

fn resume_pending(
    window: &MainWindow,
    app: &AppState,
    session: &RefCell<StudioSession>,
) -> Result<(), String> {
    let Some(key) = BlackForestLabs.load() else {
        return Ok(());
    };
    let open: HashSet<_> = app
        .nexus_store
        .list_jobs()?
        .into_iter()
        .filter(|job| job.provider == "bfl" && is_pending(job.status))
        .map(|job| job.id)
        .collect();
    for render in app.nexus_store.studio_renders()? {
        if render.polling_url.is_some() && open.contains(&render.job_id) {
            start_render(window, app, session, render, key.clone())?;
        }
    }
    Ok(())
}

fn start_render(
    window: &MainWindow,
    app: &AppState,
    session: &RefCell<StudioSession>,
    render: StudioRender,
    key: String,
) -> Result<(), String> {
    let active = session.borrow().active_renders.clone();
    if !active
        .lock()
        .map_err(|_| "Could not read the active render list.")?
        .insert(render.job_id.clone())
    {
        return Ok(());
    }
    let weak = window.as_weak();
    let store = app.nexus_store.clone();
    let paths = app.paths.clone();
    thread::spawn(move || {
        let result = crate::bfl::run(&store, &paths, &render, &key, || {
            let store = store.clone();
            let _ = weak.upgrade_in_event_loop(move |window| {
                report(&window, refresh_takes(&window, &store));
                let _ = crate::nexus_ui::refresh_jobs(&window, &store);
            });
        });
        if let Ok(mut active) = active.lock() {
            active.remove(&render.job_id);
        }
        let _ = weak.upgrade_in_event_loop(move |window| {
            let view = window.global::<StudioState>();
            match result {
                Ok(()) => view.set_status("FLUX render saved to Assets.".into()),
                Err(error) => view.set_status(error.into()),
            }
            report(&window, refresh_takes(&window, &store));
            report(
                &window,
                refresh_assets(
                    &window,
                    &store,
                    &view.get_asset_query(),
                    view.get_asset_filter(),
                ),
            );
            let _ = crate::nexus_ui::refresh_jobs(&window, &store);
            let _ = crate::nexus_ui::refresh_media(&window, &store, &paths);
        });
    });
    Ok(())
}

fn refresh_takes(window: &MainWindow, store: &NexusStore) -> Result<(), String> {
    let view = window.global::<StudioState>();
    let scene_id = view.get_scene_id();
    if scene_id.is_empty() {
        view.set_takes(ModelRc::default());
        return Ok(());
    }
    let jobs: HashMap<_, _> = store
        .list_jobs()?
        .into_iter()
        .map(|job| (job.id.clone(), job))
        .collect();
    let mut items = Vec::new();
    for render in store
        .studio_renders()?
        .into_iter()
        .filter(|render| render.scene_id == scene_id.as_str())
    {
        let Some(job) = jobs.get(&render.job_id) else {
            continue;
        };
        let cost = render
            .credits
            .map(|credits| format!(" · {credits:.2} credits"))
            .unwrap_or_default();
        let title = format!("{} · {}{}", render.draft.title, job.status.as_str(), cost);
        let detail = job.error.clone().unwrap_or_else(|| job.model_id.clone());
        items.push(StudioTakeItem {
            id: render.job_id.into(),
            title: title.into(),
            detail: detail.into(),
            asset_id: job.output_media_id.as_deref().unwrap_or_default().into(),
            resumable: render.polling_url.is_some()
                && is_pending(job.status)
                && job.error.is_some(),
        });
    }
    view.set_takes(ModelRc::new(VecModel::from(items)));
    Ok(())
}

fn setup_assets(
    window: &MainWindow,
    state: Rc<RefCell<AppState>>,
    session: Rc<RefCell<StudioSession>>,
) {
    let view = window.global::<StudioState>();
    let weak = window.as_weak();
    let app = state.clone();
    view.on_search_assets(move |query, filter| {
        if let Some(window) = weak.upgrade() {
            report(
                &window,
                refresh_assets(&window, &app.borrow().nexus_store, &query, filter),
            );
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    view.on_select_asset(move |id| {
        if let Some(window) = weak.upgrade() {
            report(&window, select_asset(&window, &app.borrow(), &id));
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    view.on_open_asset(move |id| {
        if let Some(window) = weak.upgrade() {
            let app = app.borrow();
            let result = get_asset(&app.nexus_store, &id)
                .and_then(|asset| app.paths.absolute_media_path(&asset.relative_path))
                .and_then(|path| crate::platform::open_media(&path));
            report(&window, result);
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    view.on_import_asset(move |path, kind| {
        if let Some(window) = weak.upgrade() {
            let kind = match kind {
                1 => MediaKind::Video,
                2 => MediaKind::Audio,
                _ => MediaKind::Image,
            };
            let app = app.borrow();
            let paths = app.paths.clone();
            let store = app.nexus_store.clone();
            let path = path.trim().to_owned();
            let weak = window.as_weak();
            thread::spawn(move || {
                let result = MediaLibrary::new(paths.clone(), store.clone())
                    .import_file(Path::new(&path), kind);
                let _ = weak.upgrade_in_event_loop(move |window| {
                    let view = window.global::<StudioState>();
                    let result = result.and_then(|asset| {
                        if view.get_source_path().trim() == path {
                            view.set_source_path("".into());
                        }
                        view.set_status(format!("Imported {}.", asset_name(&asset)).into());
                        show_asset(&window, &paths, &asset)?;
                        crate::nexus_ui::refresh_media(&window, &store, &paths)?;
                        refresh_assets(
                            &window,
                            &store,
                            &view.get_asset_query(),
                            view.get_asset_filter(),
                        )
                    });
                    report(&window, result);
                });
            });
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    view.on_rename_asset(move |id, label| {
        if let Some(window) = weak.upgrade() {
            let app = app.borrow();
            let view = window.global::<StudioState>();
            let result = app
                .nexus_store
                .rename_media(&id, &label)
                .and_then(|()| select_asset(&window, &app, &id))
                .and_then(|()| {
                    refresh_assets(
                        &window,
                        &app.nexus_store,
                        &view.get_asset_query(),
                        view.get_asset_filter(),
                    )
                })
                .and_then(|()| {
                    crate::nexus_ui::refresh_media(&window, &app.nexus_store, &app.paths)
                });
            report(&window, result);
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    view.on_add_reference(move |id| {
        if let Some(window) = weak.upgrade() {
            let store = app.borrow().nexus_store.clone();
            let result = add_reference(&window, &store, &workspace, &id);
            report(&window, result);
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    view.on_remove_reference(move |id| {
        if let Some(window) = weak.upgrade() {
            workspace
                .borrow_mut()
                .references
                .retain(|reference| reference != id.as_str());
            report(
                &window,
                refresh_references(&window, &app.borrow().nexus_store, &workspace),
            );
        }
    });

    let weak = window.as_weak();
    view.on_edit_asset(move |id| {
        if let Some(window) = weak.upgrade() {
            let store = state.borrow().nexus_store.clone();
            let result = get_asset(&store, &id).and_then(|asset| {
                let format = match asset.kind {
                    MediaKind::Image => StudioFormat::Image,
                    MediaKind::Video => StudioFormat::Video,
                    MediaKind::Audio => return Err("Use audio as a video reference.".into()),
                };
                apply_scene(
                    &window,
                    &store,
                    &session,
                    StudioScene {
                        id: String::new(),
                        draft: SceneDraft {
                            title: format!(
                                "Edit · {}",
                                asset_name(&asset).chars().take(105).collect::<String>()
                            ),
                            format,
                            reference_ids: vec![asset.id],
                            ..SceneDraft::default()
                        },
                    },
                );
                window.global::<StudioState>().set_tab(0);
                window
                    .global::<StudioState>()
                    .set_status("Describe what to change and what to preserve.".into());
                Ok(())
            });
            report(&window, result);
        }
    });
}

fn asset_name(asset: &MediaAsset) -> String {
    asset.label.clone().unwrap_or_else(|| {
        format!(
            "{} · {}",
            asset.kind,
            asset.id.chars().take(8).collect::<String>()
        )
    })
}

fn get_asset(store: &NexusStore, id: &str) -> Result<MediaAsset, String> {
    store
        .media_asset(id)?
        .ok_or_else(|| "Asset not found in Nexus.".into())
}

fn select_asset(window: &MainWindow, app: &AppState, id: &str) -> Result<(), String> {
    let asset = get_asset(&app.nexus_store, id)?;
    show_asset(window, &app.paths, &asset)
}

fn show_asset(window: &MainWindow, paths: &PortalPaths, asset: &MediaAsset) -> Result<(), String> {
    let view = window.global::<StudioState>();
    let path = paths.absolute_media_path(&asset.relative_path)?;
    view.set_asset_id(asset.id.clone().into());
    view.set_asset_name(asset_name(asset).into());
    view.set_asset_kind(asset.kind.to_string().into());
    view.set_preview(if asset.kind == MediaKind::Image {
        Image::load_from_path(&path).unwrap_or_default()
    } else {
        Image::default()
    });
    Ok(())
}

fn refresh_assets(
    window: &MainWindow,
    store: &NexusStore,
    query: &str,
    filter: i32,
) -> Result<(), String> {
    let kind = match filter {
        1 => Some(MediaKind::Image),
        2 => Some(MediaKind::Video),
        3 => Some(MediaKind::Audio),
        _ => None,
    };
    let query = query.trim().to_lowercase();
    let rows = store
        .list_media_assets()?
        .into_iter()
        .filter(|asset| kind.is_none_or(|kind| asset.kind == kind))
        .filter_map(|asset| {
            let title = asset_name(&asset);
            title
                .to_lowercase()
                .contains(&query)
                .then(|| StudioAssetItem {
                    id: asset.id.into(),
                    title: title.into(),
                    kind: asset.kind.to_string().into(),
                })
        })
        .collect::<Vec<_>>();
    window
        .global::<StudioState>()
        .set_assets(ModelRc::new(VecModel::from(rows)));
    Ok(())
}

fn add_reference(
    window: &MainWindow,
    store: &NexusStore,
    session: &RefCell<StudioSession>,
    id: &str,
) -> Result<(), String> {
    let kind = get_asset(store, id)?.kind;
    let format = StudioFormat::from_index(window.global::<StudioState>().get_format_index());
    if !format.accepts(kind) {
        return Err("Only image references are accepted for this format.".into());
    }
    {
        let mut session = session.borrow_mut();
        if !session.references.iter().any(|reference| reference == id) {
            if session.references.len() >= format.max_references() {
                return Err("Remove a reference before adding another for this format.".into());
            }
            session.references.push(id.into());
        }
    }
    refresh_references(window, store, session)
}

fn refresh_references(
    window: &MainWindow,
    store: &NexusStore,
    session: &RefCell<StudioSession>,
) -> Result<(), String> {
    let mut counts = [0; 3];
    let refs = reference_assets(store, &session.borrow().references)?;
    let items = refs
        .into_iter()
        .map(|asset| {
            let bucket = match asset.kind {
                MediaKind::Image => 0,
                MediaKind::Video => 1,
                MediaKind::Audio => 2,
            };
            counts[bucket] += 1;
            StudioItem {
                title: asset_name(&asset).into(),
                detail: format!(
                    "{}_{}",
                    asset.kind.to_string().to_uppercase(),
                    counts[bucket]
                )
                .into(),
                id: asset.id.into(),
            }
        })
        .collect::<Vec<_>>();
    window
        .global::<StudioState>()
        .set_references(ModelRc::new(VecModel::from(items)));
    Ok(())
}

fn setup_cut(
    window: &MainWindow,
    state: Rc<RefCell<AppState>>,
    session: Rc<RefCell<StudioSession>>,
) {
    let view = window.global::<StudioState>();
    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    view.on_add_clip(move |id| {
        if let Some(window) = weak.upgrade() {
            let store = app.borrow().nexus_store.clone();
            let scope = scope(&workspace);
            let result = (|| {
                if get_asset(&store, &id)?.kind != MediaKind::Video {
                    return Err("Only video assets can be added to a cut.".into());
                }
                let mut cut = store.studio_cut(&scope)?;
                if cut.clips.len() >= crate::studio_cut::MAX_CLIPS {
                    return Err("A cut can contain up to 24 clips.".into());
                }
                cut.clips.push(CutClip {
                    asset_id: id.into(),
                    start: 0.0,
                    end: None,
                });
                let index = cut.clips.len() as i32 - 1;
                store.save_studio_cut(&scope, &cut)?;
                refresh_cut(&window, &store, &cut)?;
                show_clip(&window, &cut, index);
                window
                    .global::<StudioState>()
                    .set_status("Added video to the cut.".into());
                Ok(())
            })();
            report(&window, result);
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    view.on_select_clip(move |index| {
        if let Some(window) = weak.upgrade() {
            let result = app
                .borrow()
                .nexus_store
                .studio_cut(&scope(&workspace))
                .map(|cut| show_clip(&window, &cut, index));
            report(&window, result);
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    view.on_move_clip(move |offset| {
        if let Some(window) = weak.upgrade() {
            let view = window.global::<StudioState>();
            let index = view.get_clip_index();
            let new_index = index + offset;
            let store = app.borrow().nexus_store.clone();
            let scope = scope(&workspace);
            let result = store.studio_cut(&scope).and_then(|mut cut| {
                if index >= 0
                    && new_index >= 0
                    && (index as usize) < cut.clips.len()
                    && (new_index as usize) < cut.clips.len()
                {
                    cut.clips.swap(index as usize, new_index as usize);
                    store.save_studio_cut(&scope, &cut)?;
                    refresh_cut(&window, &store, &cut)?;
                    show_clip(&window, &cut, new_index);
                }
                Ok(())
            });
            report(&window, result);
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    view.on_remove_clip(move || {
        if let Some(window) = weak.upgrade() {
            let index = window.global::<StudioState>().get_clip_index() as usize;
            let store = app.borrow().nexus_store.clone();
            let scope = scope(&workspace);
            let result = store.studio_cut(&scope).and_then(|mut cut| {
                if index < cut.clips.len() {
                    cut.clips.remove(index);
                    store.save_studio_cut(&scope, &cut)?;
                    refresh_cut(&window, &store, &cut)?;
                    show_clip(
                        &window,
                        &cut,
                        (index as i32).min(cut.clips.len() as i32 - 1),
                    );
                }
                Ok(())
            });
            report(&window, result);
        }
    });

    let weak = window.as_weak();
    let app = state.clone();
    let workspace = session.clone();
    view.on_set_trim(move || {
        if let Some(window) = weak.upgrade() {
            let view = window.global::<StudioState>();
            let store = app.borrow().nexus_store.clone();
            let scope = scope(&workspace);
            let result = (|| {
                let mut cut = store.studio_cut(&scope)?;
                apply_trim_fields(&window, &mut cut)?;
                store.save_studio_cut(&scope, &cut)?;
                refresh_cut(&window, &store, &cut)?;
                view.set_status("Trim saved.".into());
                Ok(())
            })();
            report(&window, result);
        }
    });

    let weak = window.as_weak();
    view.on_export_cut(move || {
        if let Some(window) = weak.upgrade() {
            report(&window, start_export(&window, &state.borrow(), &session));
        }
    });
}

fn apply_trim_fields(window: &MainWindow, cut: &mut StudioCut) -> Result<(), String> {
    let view = window.global::<StudioState>();
    let index = view.get_clip_index();
    if index < 0 {
        return Ok(());
    }
    let clip = cut
        .clips
        .get_mut(index as usize)
        .ok_or("Select a clip first.")?;
    let start = trim_seconds(&view.get_clip_start())?.unwrap_or_default();
    let end = trim_seconds(&view.get_clip_end())?;
    if end.is_some_and(|end| end <= start) {
        return Err("The trim end must be after the start.".into());
    }
    clip.start = start;
    clip.end = end;
    Ok(())
}

fn trim_seconds(value: &str) -> Result<Option<f64>, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let seconds: f64 = value
        .replace(',', ".")
        .parse()
        .map_err(|_| "Enter a number of seconds for the trim.")?;
    if !seconds.is_finite() || seconds < 0.0 {
        return Err("Trim time must be finite and at least zero seconds.".into());
    }
    Ok(Some(seconds))
}

fn show_clip(window: &MainWindow, cut: &StudioCut, index: i32) {
    let view = window.global::<StudioState>();
    if let Some(clip) = cut.clips.get(index as usize) {
        view.set_clip_index(index);
        view.set_clip_start(clip.start.to_string().into());
        view.set_clip_end(
            clip.end
                .map(|seconds| seconds.to_string())
                .unwrap_or_default()
                .into(),
        );
    } else {
        view.set_clip_index(-1);
        view.set_clip_start("0".into());
        view.set_clip_end("".into());
    }
}

fn refresh_cut(window: &MainWindow, store: &NexusStore, cut: &StudioCut) -> Result<(), String> {
    let mut items = Vec::new();
    for (index, clip) in cut.clips.iter().enumerate() {
        let title = store
            .media_asset(&clip.asset_id)?
            .as_ref()
            .map(asset_name)
            .unwrap_or_else(|| "Missing asset".into());
        let end = clip
            .end
            .map(|timestamp| format!("{timestamp:.2} s"))
            .unwrap_or_else(|| "end".into());
        items.push(StudioItem {
            id: clip.asset_id.clone().into(),
            title: format!("{:02} · {title}", index + 1).into(),
            detail: format!("{:.2} s → {end}", clip.start).into(),
        });
    }
    window
        .global::<StudioState>()
        .set_clips(ModelRc::new(VecModel::from(items)));
    Ok(())
}

fn start_export(
    window: &MainWindow,
    app: &AppState,
    session: &RefCell<StudioSession>,
) -> Result<(), String> {
    let view = window.global::<StudioState>();
    if view.get_exporting() {
        return Ok(());
    }
    let scope = scope(session);
    let mut cut = app.nexus_store.studio_cut(&scope)?;
    apply_trim_fields(window, &mut cut)?;
    cut.aspect_index = view.get_cut_aspect();
    let input = cut
        .clips
        .iter()
        .map(|clip| {
            let asset = get_asset(&app.nexus_store, &clip.asset_id)?;
            if asset.kind != MediaKind::Video {
                return Err("A cut reference no longer points to a video.".into());
            }
            let path = app.paths.absolute_media_path(&asset.relative_path)?;
            Ok(CutInput {
                path,
                start: clip.start,
                end: clip.end,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    app.nexus_store.save_studio_cut(&scope, &cut)?;
    refresh_cut(window, &app.nexus_store, &cut)?;
    let label = format!(
        "{} · Cut",
        view.get_scope_label().chars().take(145).collect::<String>()
    );
    let store = app.nexus_store.clone();
    let paths = app.paths.clone();
    let weak = window.as_weak();
    view.set_exporting(true);
    view.set_status("Exporting the cut locally…".into());
    thread::spawn(move || {
        let result = crate::studio_cut::export(
            &input,
            cut.aspect_index,
            label,
            paths.clone(),
            store.clone(),
        );
        let _ = weak.upgrade_in_event_loop(move |window| {
            let view = window.global::<StudioState>();
            view.set_exporting(false);
            let result = result.and_then(|asset| {
                view.set_status("Cut exported to Assets as an MP4.".into());
                show_asset(&window, &paths, &asset)?;
                crate::nexus_ui::refresh_media(&window, &store, &paths)?;
                refresh_assets(
                    &window,
                    &store,
                    &view.get_asset_query(),
                    view.get_asset_filter(),
                )
            });
            report(&window, result);
        });
    });
    Ok(())
}

fn setup_settings(
    window: &MainWindow,
    state: Rc<RefCell<AppState>>,
    session: Rc<RefCell<StudioSession>>,
) {
    let weak = window.as_weak();
    refresh_settings(window, &state.borrow());
    window
        .global::<StudioState>()
        .on_save_api_settings(move |bfl, openai, model| {
            if let Some(window) = weak.upgrade() {
                let result = (|| {
                    let model = model.trim();
                    if model.is_empty()
                        || model.len() > 120
                        || !model.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric()
                                || matches!(byte, b'-' | b'_' | b'.' | b':')
                        })
                    {
                        return Err("Enter a valid OpenAI model ID.".into());
                    }
                    BlackForestLabs.save(&bfl)?;
                    OpenAi.save(&openai)?;
                    let mut app = state.borrow_mut();
                    let mut settings = app.settings.clone();
                    settings.studio_model = model.to_owned();
                    app.settings_store.save(&settings)?;
                    app.settings = settings;
                    Ok(())
                })();
                let app = state.borrow();
                refresh_settings(&window, &app);
                let result = result.and_then(|()| resume_pending(&window, &app, &session));
                let message = result
                    .err()
                    .unwrap_or_else(|| "Studio API settings saved.".into());
                window
                    .global::<StudioState>()
                    .set_settings_status(message.into());
            }
        });
}

fn refresh_settings(window: &MainWindow, app: &AppState) {
    let view = window.global::<StudioState>();
    let status = |key: Option<String>| {
        if key.is_some() {
            "Key available"
        } else {
            "Key missing"
        }
    };
    view.set_model(app.settings.studio_model.clone().into());
    view.set_bfl_key_status(status(BlackForestLabs.load()).into());
    view.set_openai_key_status(status(OpenAi.load()).into());
}

fn report(window: &MainWindow, result: Result<(), String>) {
    if let Err(error) = result {
        window.global::<StudioState>().set_status(error.into());
    }
}
