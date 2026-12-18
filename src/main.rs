#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod progress;
mod recommendations;
mod runtime;
#[cfg(windows)]
mod single_instance;
mod store;
mod thumbnails;
#[cfg(test)]
mod ui_event_benchmark;
mod winter;

use engine::{Mode, Video};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};

slint::include_modules!();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobState {
    Queued,
    Active,
    Completed,
    Failed,
    Cancelled,
}

struct Job {
    video: Video,
    mode: Mode,
    quality: String,
    folder: PathBuf,
    status: JobState,
    percent: i32,
    detail: String,
    cancel: Arc<AtomicBool>,
    output_files: Vec<PathBuf>,
}

// A request for the same video in a different destination is a distinct job.
// Only identical in-flight destinations are duplicates.
fn is_pending_duplicate(
    job: &Job,
    video: &Video,
    mode: Mode,
    quality: &str,
    folder: &PathBuf,
) -> bool {
    job.video.id == video.id
        && job.mode == mode
        && (mode != Mode::Video || job.quality == quality)
        && job.folder == *folder
        && matches!(job.status, JobState::Queued | JobState::Active)
}

fn unqueued_videos(
    jobs: &[Job],
    selected: Vec<Video>,
    mode: Mode,
    quality: &str,
    folder: &PathBuf,
) -> Vec<Video> {
    // For a handful of selected videos the allocation/hash setup would cost
    // more than a short linear scan. Keep the fast path for small queues.
    if jobs.len().saturating_mul(selected.len()) <= 25_000 {
        return selected
            .into_iter()
            .filter(|video| {
                !jobs
                    .iter()
                    .any(|job| is_pending_duplicate(job, video, mode, quality, folder))
            })
            .collect();
    }
    // Only in-flight jobs with the same destination/format can be duplicates.
    // Index them once: selecting 1,000 videos beside 1,000 history entries
    // previously performed up to a million linear comparisons on the UI thread.
    let pending_ids: std::collections::HashSet<&str> = jobs
        .iter()
        .filter(|job| {
            job.mode == mode
                && (mode != Mode::Video || job.quality == quality)
                && job.folder == *folder
                && matches!(job.status, JobState::Queued | JobState::Active)
        })
        .map(|job| job.video.id.as_str())
        .collect();
    selected
        .into_iter()
        .filter(|video| !pending_ids.contains(video.id.as_str()))
        .collect()
}

fn begin_channel_request(generation: &AtomicU64) -> u64 {
    generation.fetch_add(1, Ordering::SeqCst) + 1
}

type FirstPage = (String, Vec<Video>, bool);

/// Session-only. Keep first pages separate from user selections and paging.
#[derive(Default)]
struct RecentChannels(std::collections::VecDeque<(String, std::time::Instant, FirstPage)>);

impl RecentChannels {
    fn get(&self, url: &str) -> Option<FirstPage> {
        self.0
            .iter()
            .find(|(key, time, _)| key == url && time.elapsed().as_secs() < 60)
            .map(|(_, _, page)| page.clone())
    }

    fn insert(&mut self, url: String, page: FirstPage) {
        self.0.retain(|(key, _, _)| *key != url);
        self.0.push_front((url, std::time::Instant::now(), page));
        self.0.truncate(4);
    }
}

#[derive(Default)]
struct State {
    theme: String,
    snow_disabled: bool,
    videos: Vec<(Video, bool)>,
    jobs: Vec<Job>,
    active: usize,
    pressure: usize,
    channel_name: String,
    channel_url: String,
    channel_next_start: Option<usize>,
    direct_video: Option<Video>,
    channel_history: Vec<store::SavedChannelHistory>,
    saved_channels: Vec<store::SavedChannel>,
    folder: PathBuf,
}

impl State {
    fn snapshot(&self) -> store::SavedState {
        store::SavedState {
            schema: store::SCHEMA_VERSION,
            // Keep a legacy-readable fallback so older releases can reopen the queue.
            theme: if self.theme == "christmas" {
                "red".into()
            } else {
                self.theme.clone()
            },
            christmas_theme: self.theme == "christmas",
            snow_disabled: self.snow_disabled,
            channel_name: self.channel_name.clone(),
            channel_url: self.channel_url.clone(),
            channel_next_start: self.channel_next_start,
            channel_history: self.channel_history.clone(),
            saved_channels: self.saved_channels.clone(),
            folder: self.folder.clone(),
            videos: self
                .videos
                .iter()
                .map(|(video, selected)| store::SavedVideo {
                    video: video.clone(),
                    selected: *selected,
                })
                .collect(),
            jobs: self
                .jobs
                .iter()
                .map(|job| {
                    // The worker remains Active until yt-dlp actually stops,
                    // but a requested cancellation must survive an app exit.
                    // Otherwise load() resumes it as a queued download.
                    let cancelling =
                        job.status == JobState::Active && job.cancel.load(Ordering::Relaxed);
                    store::SavedJob {
                        video: job.video.clone(),
                        mode: job.mode,
                        quality: job.quality.clone(),
                        folder: job.folder.clone(),
                        output_files: job.output_files.clone(),
                        state: match job.status {
                            JobState::Queued => store::SavedJobStatus::Queued,
                            JobState::Active if cancelling => store::SavedJobStatus::Cancelled,
                            JobState::Active => store::SavedJobStatus::Active,
                            JobState::Completed => store::SavedJobStatus::Completed,
                            JobState::Failed => store::SavedJobStatus::Failed,
                            JobState::Cancelled => store::SavedJobStatus::Cancelled,
                        },
                        detail: if cancelling {
                            "Cancelled by user.".to_owned()
                        } else {
                            job.detail.chars().take(300).collect()
                        },
                    }
                })
                .collect(),
        }
    }

    fn persist_checked(&self) -> Result<(), String> {
        store::save(&store::session_path(), &self.snapshot())
    }

    fn persist(&self) {
        if let Err(error) = self.persist_checked() {
            eprintln!("Unable to persist queue: {error}");
        }
    }
}

// Centralize all successful-load identity changes. yt-dlp controls its raw
// metadata; the same validated display name must reach the UI, pinned bar,
// current channel and persisted history.
fn apply_loaded_channel_identity(state: &mut State, canonical: &str, raw_name: &str) -> String {
    let name = recommendations::clean_name(raw_name);
    recommendations::record_success(&mut state.channel_history, &name, canonical);
    for saved in &mut state.saved_channels {
        if saved.url == canonical {
            saved.name = name.clone();
        }
    }
    state.channel_name = name.clone();
    state.channel_url = canonical.to_owned();
    name
}

fn restore_state() -> (State, Option<String>) {
    match store::load(&store::session_path()) {
        Ok(Some(mut saved)) => {
            // Upgrade old session data from the last successfully loaded
            // library. Never infer channels from a free-text search or failed
            // load: this migration needs both a saved name and real videos.
            if saved.channel_history.is_empty()
                && !saved.channel_name.is_empty()
                && !saved.channel_url.is_empty()
                && !saved.videos.is_empty()
            {
                recommendations::record_success(
                    &mut saved.channel_history,
                    &saved.channel_name,
                    &saved.channel_url,
                );
                if let Err(error) = store::save(&store::session_path(), &saved) {
                    eprintln!("Unable to migrate previous channel visit: {error}");
                }
            }
            let had_previous_content = !saved.videos.is_empty() || !saved.jobs.is_empty();
            let jobs = saved
                .jobs
                .into_iter()
                .map(|job| {
                    let status = match job.state {
                        store::SavedJobStatus::Queued | store::SavedJobStatus::Active => {
                            JobState::Queued
                        }
                        store::SavedJobStatus::Completed => JobState::Completed,
                        store::SavedJobStatus::Failed => JobState::Failed,
                        store::SavedJobStatus::Cancelled => JobState::Cancelled,
                    };
                    Job {
                        video: job.video,
                        mode: job.mode,
                        quality: job.quality,
                        folder: job.folder,
                        status,
                        percent: if status == JobState::Completed {
                            100
                        } else {
                            0
                        },
                        detail: job.detail,
                        cancel: Arc::new(AtomicBool::new(false)),
                        output_files: job.output_files,
                    }
                })
                .collect::<Vec<_>>();
            let pending = jobs
                .iter()
                .filter(|job| job.status == JobState::Queued)
                .count();
            (
                State {
                    theme: if saved.christmas_theme {
                        "christmas".into()
                    } else {
                        saved.theme
                    },
                    snow_disabled: saved.snow_disabled,
                    videos: saved
                        .videos
                        .into_iter()
                        .map(|item| (item.video, item.selected))
                        .collect(),
                    jobs,
                    active: 0,
                    pressure: 0,
                    channel_name: saved.channel_name,
                    channel_url: saved.channel_url,
                    channel_next_start: saved.channel_next_start,
                    direct_video: None,
                    channel_history: saved.channel_history,
                    saved_channels: saved.saved_channels,
                    folder: saved.folder,
                },
                if pending > 0 {
                    Some(format!(
                        "Resuming {pending} queued downloads from the saved session."
                    ))
                } else if had_previous_content {
                    Some("Saved library and download history restored.".into())
                } else {
                    None
                },
            )
        }
        Ok(None) => (
            State {
                theme: "red".into(),
                folder: default_folder(),
                ..State::default()
            },
            None,
        ),
        Err(error) => (
            State {
                theme: "red".into(),
                folder: default_folder(),
                ..State::default()
            },
            Some(format!("Saved queue could not be recovered: {error}")),
        ),
    }
}

fn reconcile_videos(
    previous: &[(Video, bool)],
    incoming: Vec<Video>,
    same_channel: bool,
) -> Vec<(Video, bool)> {
    if !same_channel {
        return incoming.into_iter().map(|video| (video, false)).collect();
    }
    // The first 200 refreshed videos may need to preserve selections from a
    // 1,000-video saved library. Avoid rescanning the library for every ID.
    // Keep the linear path for tiny lists where building a set costs more.
    if previous.len().saturating_mul(incoming.len()) > 2_000 {
        let selected_ids: std::collections::HashSet<&str> = previous
            .iter()
            .filter(|(_, selected)| *selected)
            .map(|(video, _)| video.id.as_str())
            .collect();
        return incoming
            .into_iter()
            .map(|video| {
                let retained = selected_ids.contains(video.id.as_str());
                (video, retained)
            })
            .collect();
    }
    incoming
        .into_iter()
        .map(|video| {
            let retained = previous
                .iter()
                .any(|(old, selected)| old.id == video.id && *selected);
            (video, retained)
        })
        .collect()
}

/// Append a later playlist page without losing a selection made while it was
/// loading, and without duplicating entries returned by yt-dlp.
fn append_channel_page(existing: &mut Vec<(Video, bool)>, page: Vec<Video>) -> usize {
    let mut seen: std::collections::HashSet<String> =
        existing.iter().map(|(video, _)| video.id.clone()).collect();
    let original_len = existing.len();
    for video in page {
        if existing.len() >= engine::MAX_CHANNEL_VIDEOS {
            break;
        }
        if seen.insert(video.id.clone()) {
            existing.push((video, false));
        }
    }
    existing.len() - original_len
}

#[derive(Default)]
struct ChannelPages {
    next_start: usize,
    available: bool,
    fetching: bool,
}

impl ChannelPages {
    fn restore(&mut self, stored: Option<usize>, loaded: usize) {
        self.next_start = stored.unwrap_or_else(|| {
            if loaded < engine::CHANNEL_PAGE_SIZE {
                return 0;
            }
            loaded.div_ceil(engine::CHANNEL_PAGE_SIZE) * engine::CHANNEL_PAGE_SIZE + 1
        });
        if self.next_start > engine::MAX_CHANNEL_VIDEOS {
            self.next_start = 0;
        }
        self.available = self.next_start != 0;
        self.fetching = false;
    }

    fn after_page(&mut self, start: usize, has_more: bool) {
        let next = start + engine::CHANNEL_PAGE_SIZE;
        self.restore(
            Some(if has_more && next <= engine::MAX_CHANNEL_VIDEOS {
                next
            } else {
                0
            }),
            0,
        );
    }
}

fn retain_cached_channel_videos(current: &mut Vec<(Video, bool)>, cached: Vec<(Video, bool)>) {
    let mut seen: std::collections::HashSet<String> =
        current.iter().map(|(video, _)| video.id.clone()).collect();
    current.extend(
        cached
            .into_iter()
            .filter(|(video, _)| seen.insert(video.id.clone()))
            .take(engine::MAX_CHANNEL_VIDEOS.saturating_sub(current.len())),
    );
}

fn set_visible_selection(items: &mut [(Video, bool)], search: &str, checked: bool) {
    let term = search.trim().to_lowercase();
    for (video, selected) in items {
        if video.title.to_lowercase().contains(&term) {
            *selected = checked;
        }
    }
}

fn visible_selected_count(items: &[(Video, bool)], search: &str) -> usize {
    let term = search.trim().to_lowercase();
    items
        .iter()
        .filter(|(video, selected)| {
            *selected && (term.is_empty() || video.title.to_lowercase().contains(&term))
        })
        .count()
}

fn publish_channels(ui: &MainWindow, state: &State) {
    let saved = state
        .saved_channels
        .iter()
        .map(|entry| ChannelRow {
            name: entry.name.clone().into(),
            url: entry.url.clone().into(),
        })
        .collect::<Vec<_>>();
    let suggestions = recommendations::suggested(&state.channel_history, &state.saved_channels)
        .into_iter()
        .map(|entry| ChannelRow {
            name: entry.name.into(),
            url: entry.url.into(),
        })
        .collect::<Vec<_>>();
    ui.set_saved_channels(ModelRc::from(Rc::new(VecModel::from(saved))));
    ui.set_recommended_channels(ModelRc::from(Rc::new(VecModel::from(suggestions))));
}

fn publish_video_selection_counts(ui: &MainWindow, state: &State) {
    let filter = ui.get_video_search().to_string().trim().to_lowercase();
    let visible_selected = visible_selected_count(&state.videos, &filter);
    ui.set_visible_selected_items(visible_selected as i32);
    let selected = if state.direct_video.is_some() {
        1
    } else {
        state
            .videos
            .iter()
            .filter(|(_, selected)| *selected)
            .count()
    };
    ui.set_selected_items(selected as i32);
    ui.set_selected_count(
        format!(
            "{selected} video{} selected",
            if selected == 1 { "" } else { "s" }
        )
        .into(),
    );
}

fn publish_videos(ui: &MainWindow, state: &State) {
    publish_filtered_videos(ui, state);
    publish_selected_videos(ui, state);
}

fn existing_video_thumbnails(
    model: &ModelRc<VideoRow>,
) -> std::collections::HashMap<String, slint::Image> {
    (0..model.row_count())
        .filter_map(|index| model.row_data(index))
        .filter(|row| row.thumbnail.size().width > 0)
        .map(|row| (row.id.to_string(), row.thumbnail))
        .collect()
}

fn thumbnail_for_video(
    id: &str,
    previous: &std::collections::HashMap<String, slint::Image>,
) -> slint::Image {
    previous.get(id).cloned().unwrap_or_default()
}

fn video_row_unchanged(existing: &VideoRow, refreshed: &VideoRow) -> bool {
    existing.id == refreshed.id
        && existing.title == refreshed.title
        && existing.title_long == refreshed.title_long
        && existing.detail == refreshed.detail
        && existing.secondary == refreshed.secondary
        && existing.selected == refreshed.selected
    // The thumbnail comes from the existing row or the background changed-ID
    // callback. Re-publishing identical metadata must not discard an image
    // or notify the repeater about a redundant row mutation.
}

fn publish_filtered_videos(ui: &MainWindow, state: &State) {
    publish_video_selection_counts(ui, state);
    let filter = ui.get_video_search().to_string().trim().to_lowercase();
    // Slint has a small decoded-image cache. Reopening the same image paths on
    // every keystroke is unnecessary when the image already lives in a row.
    // The asynchronous fetch callback updates these live rows when new IDs
    // become available; images for newly revealed rows load from disk once.
    let previous = ui.get_videos();
    let previous_images = existing_video_thumbnails(&previous);
    let visible_rows = state
        .videos
        .iter()
        .filter(|(video, _)| filter.is_empty() || video.title.to_lowercase().contains(&filter))
        .map(|(video, selected)| VideoRow {
            id: video.id.clone().into(),
            title: video.title.clone().into(),
            title_long: video.title.chars().count() > 55,
            detail: video.duration.clone().into(),
            secondary: if video.uploaded.is_empty() {
                state.channel_name.clone()
            } else {
                format!("Published {}", video.uploaded)
            }
            .into(),
            thumbnail: thumbnail_for_video(&video.id, &previous_images),
            selected: *selected,
        })
        .collect::<Vec<_>>();
    // Preserve the live Slint repeater and focused row during selection
    // changes. Replacing the entire model on each toggle dropped keyboard
    // focus, so Space could not toggle the same video twice in succession.
    let previous_len = previous.row_count();
    let prefix_identity = previous_len > 0
        && previous_len <= visible_rows.len()
        && visible_rows
            .iter()
            .take(previous_len)
            .enumerate()
            .all(|(index, row)| {
                previous
                    .row_data(index)
                    .is_some_and(|existing| existing.id == row.id)
            });
    if prefix_identity {
        for (index, row) in visible_rows.iter().take(previous_len).cloned().enumerate() {
            if !previous
                .row_data(index)
                .is_some_and(|existing| video_row_unchanged(&existing, &row))
            {
                previous.set_row_data(index, row);
            }
        }
        for row in visible_rows.into_iter().skip(previous_len) {
            // The view is a VecModel. Appending rows retains the scroll offset,
            // unlike replacing the repeater model at every loaded page.
            previous
                .push_row(row)
                .expect("video model supports appending rows");
        }
    } else {
        ui.set_videos(ModelRc::from(Rc::new(VecModel::from(visible_rows))));
    }
}

fn publish_selected_videos(ui: &MainWindow, state: &State) {
    // The review screen must show the complete selection, even when Library
    // search filters the visible list. Otherwise saved selections look lost.
    let mut previous_images = existing_video_thumbnails(&ui.get_selected_videos());
    previous_images.extend(existing_video_thumbnails(&ui.get_videos()));
    let selection = state
        .videos
        .iter()
        .filter_map(|(video, selected)| (*selected).then_some(video));
    let videos: Box<dyn Iterator<Item = &Video>> = match &state.direct_video {
        Some(video) => Box::new(std::iter::once(video)),
        None => Box::new(selection),
    };
    ui.set_selected_videos(ModelRc::from(Rc::new(VecModel::from(
        videos
            .map(|video| VideoRow {
                id: video.id.clone().into(),
                title: video.title.clone().into(),
                title_long: video.title.chars().count() > 55,
                detail: video.duration.clone().into(),
                secondary: if !video.uploaded.is_empty() {
                    format!("Published {}", video.uploaded)
                } else if state.direct_video.is_none() {
                    state.channel_name.clone()
                } else {
                    String::new()
                }
                .into(),
                thumbnail: thumbnail_for_video(&video.id, &previous_images),
                selected: true,
            })
            .collect::<Vec<_>>(),
    ))));
}

/// Update a checkbox in the existing Slint model without replacing its
/// ModelRc or recalculating thumbnail images. That keeps the focused repeater
/// row alive during Space/Return interaction and preserves the current filter.
fn set_video_row_selection(model: &ModelRc<VideoRow>, id: &str, selected: bool) -> bool {
    for index in 0..model.row_count() {
        let Some(mut row) = model.row_data(index) else {
            continue;
        };
        if row.id.as_str() != id {
            continue;
        }
        if row.selected != selected {
            row.selected = selected;
            model.set_row_data(index, row);
        }
        return true;
    }
    false
}

fn publish_video_selection_change(ui: &MainWindow, state: &State, id: &str, selected: bool) {
    // A checkbox changes its selection only: rebuilding the entire Library
    // model here can invalidate the Slint accessibility focus target.
    set_video_row_selection(&ui.get_videos(), id, selected);
    publish_video_selection_counts(ui, state);
    publish_selected_videos(ui, state);
}

/// A batch of fetched thumbnails changes only the corresponding image cells.
/// Rebuilding every video row on each batch repeatedly decoded all cached
/// images and recreated the selected-videos model, disturbing keyboard focus.
fn apply_thumbnail_images(
    models: &[ModelRc<VideoRow>; 2],
    images: &std::collections::HashMap<String, slint::Image>,
) {
    if images.is_empty() {
        return;
    }
    for model in models {
        for row_index in 0..model.row_count() {
            let Some(mut row) = model.row_data(row_index) else {
                continue;
            };
            if let Some(image) = images.get(row.id.as_str()) {
                row.thumbnail = image.clone();
                model.set_row_data(row_index, row);
            }
        }
    }
}

fn refresh_video_thumbnails(ui: &MainWindow, changed_ids: Vec<String>) {
    let images = changed_ids
        .into_iter()
        .filter_map(|id| {
            let path = thumbnails::cached(&id)?;
            let image = slint::Image::load_from_path(&path).ok()?;
            Some((id, image))
        })
        .collect::<std::collections::HashMap<_, _>>();
    let videos = ui.get_videos();
    let selected = ui.get_selected_videos();
    apply_thumbnail_images(&[videos, selected], &images);
}

fn visible_thumbnail_ids(model: &ModelRc<VideoRow>, first: usize, count: usize) -> Vec<String> {
    let end = first.saturating_add(count).min(model.row_count());
    (first..end)
        .chain(end..end.saturating_add(4).min(model.row_count()))
        .chain(first.saturating_sub(2)..first.min(model.row_count()))
        .filter_map(|index| model.row_data(index))
        .filter(|row| row.thumbnail.size().width == 0)
        .map(|row| row.id.to_string())
        .collect()
}

fn task_row_for_job(index: usize, job: &Job) -> TaskRow {
    TaskRow {
        job_index: index as i32,
        has_output: !job.output_files.is_empty(),
        title: job.video.title.clone().into(),
        title_long: job.video.title.chars().count() > 40,
        thumbnail: thumbnails::cached(&job.video.id)
            .and_then(|path| slint::Image::load_from_path(&path).ok())
            .unwrap_or_default(),
        detail: format!("{}  ·  {}", job.detail, job.video.duration).into(),
        metadata: format!(
            "{}  ·  {}",
            match job.mode {
                Mode::Video => "Video",
                Mode::Audio => "MP3",
                Mode::Source => "Source audio",
                Mode::Captions => "Captions",
            },
            if job.mode == Mode::Video {
                if job.quality == "best" {
                    "Best quality"
                } else {
                    &job.quality
                }
            } else if job.mode == Mode::Audio {
                "Converted"
            } else {
                "Original"
            },
        )
        .into(),
        progress: job.percent,
        state: match job.status {
            JobState::Queued => "Queued",
            JobState::Active => "Downloading",
            JobState::Completed => "Completed",
            JobState::Failed => "Failed",
            JobState::Cancelled => "Cancelled",
        }
        .into(),
    }
}

fn publish_tasks(ui: &MainWindow, state: &State) {
    let filter = ui.get_queue_filter().to_string();
    ui.set_tasks(ModelRc::from(Rc::new(VecModel::from(
        state
            .jobs
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, job)| match filter.as_str() {
                "active" => matches!(job.status, JobState::Active | JobState::Queued),
                "completed" => job.status == JobState::Completed,
                "failed" => job.status == JobState::Failed,
                _ => true,
            })
            .map(|(index, job)| task_row_for_job(index, job))
            .collect::<Vec<_>>(),
    ))));
    publish_task_counters(ui, state);
}

fn publish_task_counters(ui: &MainWindow, state: &State) {
    let done = state
        .jobs
        .iter()
        .filter(|j| j.status == JobState::Completed)
        .count();
    let failed = state
        .jobs
        .iter()
        .filter(|j| j.status == JobState::Failed)
        .count();
    ui.set_failed_items(failed as i32);
    ui.set_pending_items(
        state
            .jobs
            .iter()
            .filter(|j| matches!(j.status, JobState::Active | JobState::Queued))
            .count() as i32,
    );
    ui.set_finished_items(
        state
            .jobs
            .iter()
            .filter(|j| {
                matches!(
                    j.status,
                    JobState::Completed | JobState::Failed | JobState::Cancelled
                )
            })
            .count() as i32,
    );
    ui.set_queue_count(
        format!(
            "{} total  •  {} active  •  {} completed  •  {} failed",
            state.jobs.len(),
            state.active,
            done,
            failed
        )
        .into(),
    );
}

/// Update the lifecycle of a stable job in the existing newest-first model.
/// For filtered queues a status transition may add/remove a row, so callers
/// must rebuild the filtered model instead.
fn set_task_row_lifecycle(model: &ModelRc<TaskRow>, index: usize, job: &Job) -> bool {
    let mut start = 0;
    let mut end = model.row_count();
    while start < end {
        let middle = start + (end - start) / 2;
        let Some(mut row) = model.row_data(middle) else {
            return false;
        };
        match row.job_index.cmp(&(index as i32)) {
            std::cmp::Ordering::Greater => start = middle + 1,
            std::cmp::Ordering::Less => end = middle,
            std::cmp::Ordering::Equal => {
                row.has_output = !job.output_files.is_empty();
                row.progress = job.percent;
                row.detail = format!("{}  ·  {}", job.detail, job.video.duration).into();
                row.state = match job.status {
                    JobState::Queued => "Queued",
                    JobState::Active => "Downloading",
                    JobState::Completed => "Completed",
                    JobState::Failed => "Failed",
                    JobState::Cancelled => "Cancelled",
                }
                .into();
                model.set_row_data(middle, row);
                return true;
            }
        }
    }
    false
}

/// Locate an existing row or its insertion point in the newest-first model.
fn task_row_position(model: &ModelRc<TaskRow>, index: usize) -> Option<(usize, bool)> {
    let mut start = 0;
    let mut end = model.row_count();
    while start < end {
        let middle = start + (end - start) / 2;
        let row = model.row_data(middle)?;
        match row.job_index.cmp(&(index as i32)) {
            std::cmp::Ordering::Greater => start = middle + 1,
            std::cmp::Ordering::Less => end = middle,
            std::cmp::Ordering::Equal => return Some((middle, true)),
        }
    }
    Some((start, false))
}

fn task_status_matches_filter(filter: &str, status: JobState) -> bool {
    match filter {
        "active" => matches!(status, JobState::Active | JobState::Queued),
        "completed" => status == JobState::Completed,
        "failed" => status == JobState::Failed,
        _ => true,
    }
}

/// A completion changes at most one row's membership, and starting a queued
/// replacement changes only its state. Preserve the filtered VecModel and all
/// unaffected rows, falling back to a full rebuild on unexpected model state.
fn update_task_membership(
    model: &ModelRc<TaskRow>,
    index: usize,
    job: &Job,
    was_visible: bool,
    now_visible: bool,
) -> bool {
    let Some((position, exists)) = task_row_position(model, index) else {
        return false;
    };
    if exists != was_visible {
        return false;
    }
    match (exists, now_visible) {
        (true, true) => set_task_row_lifecycle(model, index, job),
        (true, false) => model.remove_row(position).is_ok(),
        (false, true) => model
            .insert_row(position, task_row_for_job(index, job))
            .is_ok(),
        (false, false) => true,
    }
}

/// Keep queue rows stable on routine completed-job transitions. Once filters
/// change membership, or a new job changes the queue length, rebuild once.
fn publish_scheduled_changes(
    ui: &MainWindow,
    state: &State,
    finished: usize,
    newly_active: &[usize],
) {
    let tasks = ui.get_tasks();
    let filter = ui.get_queue_filter();
    if !matches!(filter.as_str(), "all" | "active" | "completed" | "failed")
        || (filter.as_str() == "all" && tasks.row_count() != state.jobs.len())
    {
        publish_tasks(ui, state);
        return;
    }
    let was_active_visible = task_status_matches_filter(&filter, JobState::Active);
    let was_queued_visible = task_status_matches_filter(&filter, JobState::Queued);
    if !update_task_membership(
        &tasks,
        finished,
        &state.jobs[finished],
        was_active_visible,
        task_status_matches_filter(&filter, state.jobs[finished].status),
    ) || newly_active.iter().any(|&index| {
        !update_task_membership(
            &tasks,
            index,
            &state.jobs[index],
            was_queued_visible,
            task_status_matches_filter(&filter, state.jobs[index].status),
        )
    }) {
        publish_tasks(ui, state);
        return;
    }
    publish_task_counters(ui, state);
}

/// Progress changes only one task. Queue rows are always newest-first (see
/// publish_tasks), including after status filters. Binary search avoids
/// cloning hundreds of Slint row values for each progress update while
/// retaining the existing model, scroll position and accessibility focus.
fn set_task_row_progress(
    model: &ModelRc<TaskRow>,
    job_index: usize,
    percent: i32,
    detail: &str,
    duration: &str,
) -> bool {
    let mut start = 0;
    let mut end = model.row_count();
    while start < end {
        let middle = start + (end - start) / 2;
        let Some(mut row) = model.row_data(middle) else {
            return false;
        };
        match row.job_index.cmp(&(job_index as i32)) {
            std::cmp::Ordering::Greater => start = middle + 1,
            std::cmp::Ordering::Less => end = middle,
            std::cmp::Ordering::Equal => {
                row.progress = percent;
                row.detail = format!("{detail}  ·  {duration}").into();
                model.set_row_data(middle, row);
                return true;
            }
        }
    }
    false
}

fn cancel_job(job: &mut Job) -> bool {
    match job.status {
        JobState::Queued => {
            job.status = JobState::Cancelled;
            job.detail = "Cancelled before starting.".into();
            true
        }
        JobState::Active => {
            job.cancel.store(true, Ordering::Relaxed);
            job.detail = "Cancelling download...".into();
            true
        }
        _ => false,
    }
}

fn retry_job(job: &mut Job) -> bool {
    if job.status != JobState::Failed {
        return false;
    }
    job.status = JobState::Queued;
    job.detail = "Retry queued...".into();
    job.percent = 0;
    job.cancel = Arc::new(AtomicBool::new(false));
    true
}

/// Do not discard download history in memory unless its removal was committed
/// to the session file. Otherwise a denied write leaves the UI claiming the
/// history was cleared while the next startup restores all of it.
fn clear_finished_and_commit(state: &mut State, session: &Path) -> Result<usize, String> {
    if state.active > 0 || state.jobs.iter().any(|job| job.status == JobState::Queued) {
        return Err("Wait until the download queue is idle before clearing history.".into());
    }
    let mut snapshot = state.snapshot();
    snapshot.jobs.retain(|job| {
        matches!(
            job.state,
            store::SavedJobStatus::Queued | store::SavedJobStatus::Active
        )
    });
    store::save(session, &snapshot)?;
    let previous = state.jobs.len();
    state
        .jobs
        .retain(|job| matches!(job.status, JobState::Queued | JobState::Active));
    Ok(previous - state.jobs.len())
}

fn publish(ui: &MainWindow, state: &State) {
    publish_videos(ui, state);
    publish_tasks(ui, state);
}

// Back off only on transport pressure. A missing video, unavailable
// captions or a cancelled transfer says nothing about available bandwidth.
fn next_pressure(current: usize, error: Option<&str>) -> usize {
    match error {
        None => current.saturating_sub(1),
        Some(message) => {
            let message = message.to_ascii_lowercase();
            if [
                "http error 429",
                "http error 503",
                "timed out",
                "connection reset",
                "too many requests",
            ]
            .iter()
            .any(|needle| message.contains(needle))
            {
                engine::MAX_PARALLEL - 1
            } else {
                current
            }
        }
    }
}

fn fragment_limit(running: usize, pressure: usize) -> usize {
    if pressure != 0 {
        1
    } else {
        (8 / running.max(1)).clamp(2, 8)
    }
}

fn schedule(ui: &MainWindow, state: &Arc<Mutex<State>>, yt_dlp: PathBuf, ffmpeg: PathBuf) {
    schedule_after_completion(ui, state, yt_dlp, ffmpeg, None);
}

type ScheduledJob = (usize, Video, Mode, String, PathBuf, Arc<AtomicBool>);

/// Reserve the next slots and durably record their Active states before any
/// subprocess launches. A failed save must not launch downloads that a restart
/// would not know about. Restore the in-memory reservations on failure.
fn reserve_and_commit_jobs(
    state: &mut State,
    session: &Path,
    max_parallel: usize,
) -> Result<Vec<ScheduledJob>, String> {
    let previous_active = state.active;
    let mut to_start = Vec::new();
    let mut previous_details = Vec::new();
    for index in 0..state.jobs.len() {
        if state.active >= max_parallel {
            break;
        }
        if state.jobs[index].status != JobState::Queued {
            continue;
        }
        previous_details.push((index, state.jobs[index].detail.clone()));
        state.jobs[index].status = JobState::Active;
        state.jobs[index].detail = "Preparing download…".into();
        state.active += 1;
        let job = &state.jobs[index];
        to_start.push((
            index,
            job.video.clone(),
            job.mode,
            job.quality.clone(),
            job.folder.clone(),
            job.cancel.clone(),
        ));
    }
    if let Err(error) = store::save(session, &state.snapshot()) {
        for (index, detail) in previous_details {
            state.jobs[index].status = JobState::Queued;
            state.jobs[index].detail = detail;
        }
        state.active = previous_active;
        return Err(error);
    }
    Ok(to_start)
}

fn schedule_after_completion(
    ui: &MainWindow,
    state: &Arc<Mutex<State>>,
    yt_dlp: PathBuf,
    ffmpeg: PathBuf,
    finished_index: Option<usize>,
) {
    let (to_start, running, pressure) = {
        let mut state = state.lock().unwrap();
        let limit = engine::MAX_PARALLEL - state.pressure;
        match reserve_and_commit_jobs(&mut state, &store::session_path(), limit) {
            Ok(to_start) => {
                if ui.get_queue_save_failed() {
                    ui.set_queue_save_failed(false);
                    ui.set_queue_error("".into());
                }
                if let Some(finished) = finished_index {
                    let newly_active = to_start.iter().map(|item| item.0).collect::<Vec<_>>();
                    publish_scheduled_changes(ui, &state, finished, &newly_active);
                } else {
                    publish_tasks(ui, &state);
                }
                (to_start, state.active, state.pressure)
            }
            Err(error) => {
                ui.set_queue_save_failed(true);
                publish_tasks(ui, &state);
                show_queue_error(
                    ui,
                    format!(
                        "Could not save download queue; no new downloads were started. {error}"
                    ),
                );
                return;
            }
        }
    };
    for (index, video, mode, quality, folder, cancel) in to_start {
        let weak = ui.as_weak();
        let state_for_progress = Arc::downgrade(state);
        let progress_mailbox = Arc::new(progress::ProgressMailbox::default());
        let yt_dlp = yt_dlp.clone();
        let ffmpeg = ffmpeg.clone();
        std::thread::spawn(move || {
            let progress_ui = weak.clone();
            let progress_state = state_for_progress.clone();
            let progress_mailbox_for_worker = progress_mailbox.clone();
            let result = engine::download_video(
                engine::DownloadSpec {
                    fragments: fragment_limit(running, pressure),
                    executable: &yt_dlp,
                    ffmpeg: &ffmpeg,
                    video: &video,
                    mode,
                    quality: &quality,
                    folder: &folder,
                },
                cancel.clone(),
                move |percent, detail| {
                    if !progress_mailbox_for_worker.publish(percent, detail) {
                        return;
                    }
                    let weak = progress_ui.clone();
                    let state = progress_state.clone();
                    let mailbox = progress_mailbox_for_worker.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some((percent, detail)) = mailbox.consume() else {
                            return;
                        };
                        if let (Some(ui), Some(state)) = (weak.upgrade(), state.upgrade()) {
                            let mut value = state.lock().unwrap();
                            if let Some(job) = value.jobs.get_mut(index) {
                                if job.status != JobState::Active
                                    || job.cancel.load(Ordering::Relaxed)
                                {
                                    return;
                                }
                                job.percent = percent;
                                job.detail = detail;
                                // Queue filter can exclude this active job.
                                // On visible rows, update only the changed
                                // task; the counters and statuses are static.
                                if matches!(ui.get_queue_filter().as_str(), "all" | "active") {
                                    set_task_row_progress(
                                        &ui.get_tasks(),
                                        index,
                                        job.percent,
                                        &job.detail,
                                        &job.video.duration,
                                    );
                                }
                            }
                        }
                    });
                },
            );
            let _ = slint::invoke_from_event_loop(move || {
                let (Some(ui), Some(state)) = (weak.upgrade(), state_for_progress.upgrade()) else {
                    return;
                };
                {
                    let mut value = state.lock().unwrap();
                    if !cancel.load(Ordering::Relaxed) {
                        value.pressure = next_pressure(
                            value.pressure,
                            result.as_ref().err().map(String::as_str),
                        );
                    }
                    if let Some(job) = value.jobs.get_mut(index) {
                        job.status = match &result {
                            Ok(_) => JobState::Completed,
                            Err(_) if cancel.load(Ordering::Relaxed) => JobState::Cancelled,
                            Err(_) => JobState::Failed,
                        };
                        job.percent = if job.status == JobState::Completed {
                            100
                        } else {
                            job.percent
                        };
                        job.detail = match result {
                            Ok(files) => {
                                job.output_files = files
                                    .into_iter()
                                    .filter(|path| store::valid_output_path(path))
                                    .take(store::MAX_OUTPUT_FILES)
                                    .collect();
                                "Saved successfully".to_owned()
                            }
                            Err(message) => message,
                        };
                    }
                    value.active = value.active.saturating_sub(1);
                }
                schedule_after_completion(&ui, &state, yt_dlp, ffmpeg, Some(index));
            });
        });
    }
}

fn existing_download_output(folder: &Path, outputs: &[PathBuf]) -> Option<PathBuf> {
    let root = folder.canonicalize().ok()?;
    outputs
        .iter()
        .filter_map(|path| path.canonicalize().ok())
        .find(|path| path.starts_with(&root) && path.is_file())
}

#[cfg(windows)]
fn select_in_explorer(explorer: &mut std::process::Command, file: &Path) {
    use std::os::windows::process::CommandExt;
    let path = file.to_string_lossy();
    let path = if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
    };
    explorer.raw_arg(format!(r#"/select,"{path}""#));
}

#[cfg(not(windows))]
fn select_in_explorer(explorer: &mut std::process::Command, file: &Path) {
    explorer.arg(file);
}

fn show_direct_video(ui: &MainWindow, state: &mut State, video: Video) {
    state.direct_video = Some(video);
    ui.set_direct_video_setup(true);
    publish_video_selection_counts(ui, state);
    publish_selected_videos(ui, state);
}

fn default_folder() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Downloads").join("YouTube Downloader")
}

fn show_error(ui: &MainWindow, text: impl Into<String>) {
    ui.set_status_text(text.into().into());
}

fn show_channel_error(ui: &MainWindow, text: impl Into<String>) {
    let message = text.into();
    ui.set_channel_error(message.clone().into());
    show_error(ui, message);
}

fn show_channel_load_error(ui: &MainWindow, current: &State, error: String) {
    if current.videos.is_empty() {
        show_channel_error(ui, error);
    } else {
        show_channel_error(
            ui,
            format!(
                "{error} Still showing videos from {}.",
                current.channel_name
            ),
        );
    }
}

fn show_download_error(ui: &MainWindow, text: impl Into<String>) {
    let message = text.into();
    ui.set_download_error(message.clone().into());
    show_error(ui, message);
}

fn show_queue_error(ui: &MainWindow, text: impl Into<String>) {
    let message = text.into();
    ui.set_queue_error(message.clone().into());
    show_error(ui, message);
}

fn register_appearance(
    ui: &MainWindow,
    state: &Arc<Mutex<State>>,
    save_appearance: impl Fn(&State) + Clone + 'static,
) {
    ui.set_plough_width(winter::PLOUGH_WIDTH);
    let snow_flakes = Rc::new(VecModel::from(vec![SnowFlake::default(); winter::FLAKES]));
    ui.set_snow_flakes(ModelRc::from(snow_flakes.clone()));
    let snow_timer = Rc::new(slint::Timer::default());
    let sync_snow = {
        let snow_timer = snow_timer.clone();
        let snow_window = ui.as_weak();
        let snow = Rc::new(std::cell::RefCell::new(winter::Winter::new()));
        move |ui: &MainWindow| {
            if ui.get_theme() != "christmas" || !ui.get_winter_motion() {
                snow_timer.stop();
                return;
            }
            if snow_timer.running() {
                return;
            }
            let snow_window = snow_window.clone();
            let snow_flakes = snow_flakes.clone();
            let snow = snow.clone();
            snow_timer.start(
                slint::TimerMode::Repeated,
                std::time::Duration::from_millis(winter::INTERVAL_MS),
                move || {
                    let Some(ui) = snow_window.upgrade() else {
                        return;
                    };
                    if ui.window().is_minimized() || !ui.window().is_visible() {
                        return;
                    }
                    let mut snow = snow.borrow_mut();
                    let size = ui.window().size();
                    let scale = ui.window().scale_factor();
                    snow.step(
                        size.width as f32 / scale,
                        (size.height as f32 / scale - 93.0).max(1.0),
                    );
                    snow.sync(&snow_flakes);
                    if ui.get_snow_path() != snow.path {
                        ui.set_snow_path(snow.path.clone());
                    }
                    ui.set_plough_spray(snow.spray());
                    ui.set_snow_digger(snow.digger);
                },
            );
        }
    };
    sync_snow(ui);
    ui.on_change_theme({
        let state = state.clone();
        let weak = ui.as_weak();
        let sync_snow = sync_snow.clone();
        let save_appearance = save_appearance.clone();
        move |theme| {
            let theme = theme.to_string();
            if !matches!(theme.as_str(), "red" | "mono" | "christmas") {
                return;
            }
            if let Some(ui) = weak.upgrade() {
                if ui.get_theme() != theme.as_str() {
                    ui.set_theme(theme.clone().into());
                    sync_snow(&ui);
                }
                let mut value = state.lock().unwrap();
                if value.theme != theme {
                    value.theme = theme;
                    save_appearance(&value);
                }
            }
        }
    });

    ui.on_change_winter_motion({
        let state = state.clone();
        let weak = ui.as_weak();
        move |enabled| {
            if let Some(ui) = weak.upgrade() {
                if ui.get_winter_motion() != enabled {
                    ui.set_winter_motion(enabled);
                    sync_snow(&ui);
                }
                let mut value = state.lock().unwrap();
                let disabled = !enabled;
                if value.snow_disabled != disabled {
                    value.snow_disabled = disabled;
                    save_appearance(&value);
                }
            }
        }
    });
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--verify-embedded-runtime") {
        runtime::verify_embedded_runtime().map_err(std::io::Error::other)?;
        return Ok(());
    }
    #[cfg(windows)]
    let _instance = if std::env::var("YTD_UI_SMOKE_PREVIEW").as_deref() == Ok("1") {
        // Synthetic screenshot sessions use a separate app-data directory and
        // must not interrupt a running user's desktop downloader.
        None
    } else {
        Some(single_instance::InstanceGuard::acquire()?)
    };
    let ui = MainWindow::new()?;
    let (loaded_state, restore_notice) = restore_state();
    let folder = loaded_state.folder.clone();
    ui.set_channel_url(loaded_state.channel_url.clone().into());
    if !loaded_state.channel_name.is_empty() {
        ui.set_channel_name(loaded_state.channel_name.clone().into());
    }
    let state = Arc::new(Mutex::new(loaded_state));
    publish_channels(&ui, &state.lock().unwrap());
    let pages = Arc::new(Mutex::new(ChannelPages::default()));
    {
        let mut paging = pages.lock().unwrap();
        let state = state.lock().unwrap();
        paging.restore(state.channel_next_start, state.videos.len());
        ui.set_more_available(paging.available);
    }
    ui.on_request_thumbnails({
        let weak = ui.as_weak();
        let worker = thumbnails::VisibleThumbnailLoader::new({
            let weak = weak.clone();
            move |ids| {
                let weak = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        refresh_video_thumbnails(&ui, ids);
                    }
                });
            }
        });
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let ids = match ui.get_page().as_str() {
                "discover" => visible_thumbnail_ids(
                    &ui.get_videos(),
                    ui.get_library_first_row().max(0) as usize,
                    ui.get_library_visible_rows().max(1) as usize,
                ),
                "setup" => visible_thumbnail_ids(
                    &ui.get_selected_videos(),
                    ui.get_selection_first_row().max(0) as usize,
                    if ui.get_direct_video_setup() {
                        1
                    } else {
                        ui.get_selection_visible_rows().max(1) as usize
                    },
                ),
                _ => Vec::new(),
            };
            worker.request(ids);
        }
    });
    ui.on_leave_direct_video({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.lock().unwrap();
            if state.direct_video.take().is_some() {
                ui.set_direct_video_setup(false);
                publish_videos(&ui, &state);
            }
        }
    });
    ui.set_download_folder(folder.display().to_string().into());
    {
        let value = state.lock().unwrap();
        ui.set_theme(value.theme.clone().into());
        ui.set_winter_motion(!value.snow_disabled);
    }
    // Visual smoke tests override only the displayed palette, without
    // modifying the user's persisted preference.
    if let Ok(theme) = std::env::var("YTD_UI_SMOKE_THEME") {
        if matches!(theme.as_str(), "red" | "mono") {
            ui.set_theme(theme.into());
        }
    }
    if let Ok(page) = std::env::var("YTD_UI_SMOKE_PAGE") {
        if matches!(page.as_str(), "discover" | "setup" | "queue" | "legal") {
            ui.set_page(page.into());
        }
    }
    // Deterministic UI snapshots for error layouts. Only the explicitly
    // isolated smoke-preview process accepts these test-only values.
    if std::env::var("YTD_UI_SMOKE_PREVIEW").as_deref() == Ok("1") {
        match std::env::var("YTD_UI_SMOKE_ERROR").as_deref() {
            Ok("channel") => ui.set_channel_error(
                "Enter a valid YouTube channel URL, then try loading again.".into(),
            ),
            Ok("download") => ui.set_download_error(
                "Choose an accessible destination folder and try again.".into(),
            ),
            Ok("queue") => ui.set_queue_error("The download folder is no longer available.".into()),
            _ => {}
        }
    }
    ui.on_minimize_window({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().set_minimized(true);
            }
        }
    });
    ui.on_close_window({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                let _ = ui.hide();
                let _ = slint::quit_event_loop();
            }
        }
    });
    ui.on_toggle_maximize({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                let window = ui.window();
                let maximized = !window.is_maximized();
                window.set_fullscreen(false);
                window.set_maximized(maximized);
                ui.set_fullscreen_active(false);
                ui.set_maximized_active(maximized);
            }
        }
    });
    ui.on_toggle_fullscreen({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                let window = ui.window();
                let fullscreen = !window.is_fullscreen();
                window.set_fullscreen(fullscreen);
                ui.set_fullscreen_active(fullscreen);
                ui.set_maximized_active(window.is_maximized());
            }
        }
    });
    register_appearance(&ui, &state, State::persist);

    ui.set_preparing_tools(true);
    show_error(
        &ui,
        restore_notice.unwrap_or_else(|| "Ready. Paste a channel or video link.".into()),
    );

    ui.on_add_recommended_channel({
        let weak = ui.as_weak();
        let state = state.clone();
        move |url| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut value = state.lock().unwrap();
            let history = value.channel_history.clone();
            if recommendations::add_saved(&history, &mut value.saved_channels, &url) {
                value.persist();
                publish_channels(&ui, &value);
            }
        }
    });
    ui.on_remove_saved_channel({
        let weak = ui.as_weak();
        let state = state.clone();
        move |url| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut value = state.lock().unwrap();
            if recommendations::remove_saved(&mut value.saved_channels, &url) {
                value.persist();
                publish_channels(&ui, &value);
            }
        }
    });
    ui.on_open_saved_channel({
        let weak = ui.as_weak();
        let state = state.clone();
        move |url| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let url = url.to_string();
            if ui.get_loading()
                || !state
                    .lock()
                    .unwrap()
                    .saved_channels
                    .iter()
                    .any(|saved| saved.url == url)
            {
                return;
            }
            ui.set_page("discover".into());
            ui.set_channel_url(url.into());
            ui.invoke_load_channel();
        }
    });

    let metadata_cancel = Rc::new(std::cell::RefCell::new(Arc::new(AtomicBool::new(false))));
    let channel_request_generation = Arc::new(AtomicU64::new(0));
    ui.on_cancel_lookup({
        let weak = ui.as_weak();
        let pages = pages.clone();
        let metadata_cancel = metadata_cancel.clone();
        let generation = channel_request_generation.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_loading() {
                return;
            }
            begin_channel_request(&generation);
            metadata_cancel.borrow().store(true, Ordering::Relaxed);
            ui.set_loading(false);
            ui.set_more_available(pages.lock().unwrap().available);
            show_error(&ui, "Lookup cancelled.");
        }
    });
    ui.on_load_channel({
        let weak = ui.as_weak();
        let state = state.clone();
        let pages = pages.clone();
        let recent = Arc::new(Mutex::new(RecentChannels::default()));
        let metadata_cancel = metadata_cancel.clone();
        let channel_request_generation = channel_request_generation.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // Even an invalid newer attempt supersedes an earlier in-flight
            // request. Otherwise the older response can replace its error.
            let cancel = Arc::new(AtomicBool::new(false));
            metadata_cancel
                .replace(cancel.clone())
                .store(true, Ordering::Relaxed);
            let generation = begin_channel_request(&channel_request_generation);
            {
                let mut paging = pages.lock().unwrap();
                // The new request supersedes any in-flight page, but the
                // committed library keeps its cursor until a load succeeds.
                paging.fetching = false;
                ui.set_loading_more(false);
            }
            let input = ui.get_channel_url().to_string();
            let link = engine::video_url(&input).and_then(|video| match video {
                Some(url) => Ok((url, true)),
                None => engine::channel_url(&input).map(|url| (url, false)),
            });
            let (canonical, is_video) = match link {
                Ok(link) => link,
                Err(error) => {
                    ui.set_loading(false);
                    ui.set_more_available(pages.lock().unwrap().available);
                    show_channel_load_error(&ui, &state.lock().unwrap(), error);
                    return;
                }
            };
            ui.set_channel_error("".into());
            if is_video {
                ui.set_loading(true);
                show_error(&ui, "Looking up video…");
                let weak = weak.clone();
                let state = Arc::downgrade(&state);
                let pages = pages.clone();
                let channel_request_generation = channel_request_generation.clone();
                std::thread::spawn(move || {
                    let result = engine::find_dependency("yt-dlp.exe")
                        .and_then(|exe| engine::load_video(&exe, &canonical, cancel));
                    let _ = slint::invoke_from_event_loop(move || {
                        if channel_request_generation.load(Ordering::SeqCst) != generation {
                            return;
                        }
                        let (Some(ui), Some(state)) = (weak.upgrade(), state.upgrade()) else {
                            return;
                        };
                        ui.set_loading(false);
                        ui.set_more_available(pages.lock().unwrap().available);
                        match result {
                            Ok(video) => {
                                show_direct_video(&ui, &mut state.lock().unwrap(), video);
                                ui.set_download_error("".into());
                                ui.set_page("setup".into());
                                ui.invoke_request_thumbnails();
                                show_error(&ui, "Video ready. Choose your download options.");
                            }
                            Err(error) => {
                                show_channel_load_error(&ui, &state.lock().unwrap(), error)
                            }
                        }
                    });
                });
                return;
            }
            let same_channel = state.lock().unwrap().channel_url == canonical;
            ui.set_loading(true);
            show_error(&ui, "Scanning channel with yt-dlp…");
            let state = Arc::downgrade(&state);
            let weak = weak.clone();
            let pages = pages.clone();
            let channel_request_generation = channel_request_generation.clone();
            let recent = recent.clone();
            std::thread::spawn(move || {
                // Explicitly reloading the open channel always refreshes it.
                let cached = if same_channel {
                    None
                } else {
                    recent.lock().unwrap().get(&canonical)
                };
                let hit = cached.is_some();
                let result = cached.map(Ok).unwrap_or_else(|| {
                    engine::find_dependency("yt-dlp.exe")
                        .and_then(|exe| engine::load_channel(&exe, &canonical, cancel))
                });
                let _ = slint::invoke_from_event_loop(move || {
                    if channel_request_generation.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    let (Some(ui), Some(state)) = (weak.upgrade(), state.upgrade()) else {
                        return;
                    };
                    ui.set_loading(false);
                    match result {
                        Ok((name, videos, has_more)) => {
                            let page_len = videos.len();
                            if hit {
                                show_error(&ui, "Recent uploads restored. Load again to refresh.");
                            } else {
                                recent.lock().unwrap().insert(
                                    canonical.clone(),
                                    (name.clone(), videos.clone(), has_more),
                                );
                                show_error(
                                    &ui,
                                    format!("Loaded {page_len} videos. Select which to download."),
                                );
                            }
                            {
                                let mut value = state.lock().unwrap();
                                let clean_name =
                                    apply_loaded_channel_identity(&mut value, &canonical, &name);
                                ui.set_channel_name(clean_name.into());
                                let previous = std::mem::take(&mut value.videos);
                                value.videos = reconcile_videos(&previous, videos, same_channel);
                                // Displayed rows may be fewer than the raw
                                // page size, so a row index is not a page boundary.
                                if same_channel
                                    && (has_more || previous.len() > engine::CHANNEL_PAGE_SIZE)
                                {
                                    retain_cached_channel_videos(&mut value.videos, previous);
                                }
                                let mut paging = pages.lock().unwrap();
                                if same_channel
                                    && has_more
                                    && (paging.next_start > engine::CHANNEL_PAGE_SIZE + 1
                                        || value.videos.len() > page_len)
                                {
                                    let next_start = paging.next_start;
                                    paging.restore(Some(next_start), 0);
                                } else {
                                    paging.after_page(1, has_more);
                                }
                                value.channel_next_start = Some(paging.next_start);
                                value.persist();
                                publish_channels(&ui, &value);
                                ui.set_more_available(paging.available);
                            }
                            ui.set_more_error("".into());
                            if !same_channel {
                                ui.set_video_search("".into());
                            }
                            publish_videos(&ui, &state.lock().unwrap());
                            ui.invoke_request_thumbnails();
                        }
                        Err(error) => {
                            ui.set_more_available(pages.lock().unwrap().available);
                            show_channel_load_error(&ui, &state.lock().unwrap(), error);
                        }
                    }
                });
            });
        }
    });

    ui.on_load_more({
        let weak = ui.as_weak();
        let state = state.clone();
        let pages = pages.clone();
        let channel_request_generation = channel_request_generation.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_loading() {
                return;
            }
            let start = {
                let mut paging = pages.lock().unwrap();
                if paging.fetching || (!paging.available && ui.get_more_error().is_empty()) {
                    return;
                }
                paging.fetching = true;
                paging.next_start
            };
            let generation = channel_request_generation.load(Ordering::SeqCst);
            let url = state.lock().unwrap().channel_url.clone();
            let cancel = metadata_cancel.borrow().clone();
            ui.set_more_available(false);
            ui.set_loading_more(true);
            ui.set_more_error("".into());
            let weak = weak.clone();
            let pages = pages.clone();
            let state = Arc::downgrade(&state);
            let channel_request_generation = channel_request_generation.clone();
            std::thread::spawn(move || {
                let result = engine::find_dependency("yt-dlp.exe")
                    .and_then(|exe| engine::load_channel_page(&exe, &url, start, cancel));
                let _ = slint::invoke_from_event_loop(move || {
                    if channel_request_generation.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    let (Some(ui), Some(state)) = (weak.upgrade(), state.upgrade()) else {
                        return;
                    };
                    ui.set_loading_more(false);
                    match result {
                        Ok((_name, incoming, has_more)) => {
                            let appended = {
                                let mut current = state.lock().unwrap();
                                if current.channel_url != url {
                                    return;
                                }
                                let added = append_channel_page(&mut current.videos, incoming);
                                let mut paging = pages.lock().unwrap();
                                paging.after_page(start, has_more);
                                current.channel_next_start = Some(paging.next_start);
                                current.persist();
                                ui.set_more_available(paging.available);
                                added
                            };
                            if appended > 0 {
                                publish_videos(&ui, &state.lock().unwrap());
                                ui.invoke_request_thumbnails();
                            }
                            show_error(
                                &ui,
                                format!(
                                    "{} channel videos loaded.",
                                    state.lock().unwrap().videos.len()
                                ),
                            );
                        }
                        Err(error) => {
                            pages.lock().unwrap().fetching = false;
                            ui.set_more_error(
                                format!("Could not load more videos: {error}").into(),
                            );
                            ui.set_more_available(false);
                        }
                    }
                });
            });
        }
    });

    ui.on_toggle_video({
        let weak = ui.as_weak();
        let state = state.clone();
        move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let mut value = state.lock().unwrap();
            let Some((_, selected)) = value
                .videos
                .iter_mut()
                .find(|(video, _)| video.id == id.as_str())
            else {
                return;
            };
            *selected = !*selected;
            let selected = *selected;
            value.persist();
            publish_video_selection_change(&ui, &value, id.as_str(), selected);
        }
    });
    ui.on_search_videos({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                // The review selection is unchanged by searching. Rebuilding
                // that second list on every keystroke can decode hundreds
                // more thumbnails and invalidate its accessibility model.
                publish_filtered_videos(&ui, &state.lock().unwrap());
                ui.invoke_request_thumbnails();
            }
        }
    });
    ui.on_filter_tasks({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                publish_tasks(&ui, &state.lock().unwrap());
            }
        }
    });
    ui.on_select_all({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let search = ui.get_video_search().to_string();
            set_visible_selection(&mut state.lock().unwrap().videos, &search, true);
            state.lock().unwrap().persist();
            publish_videos(&ui, &state.lock().unwrap());
        }
    });
    ui.on_clear_selection({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let search = ui.get_video_search().to_string();
            set_visible_selection(&mut state.lock().unwrap().videos, &search, false);
            state.lock().unwrap().persist();
            publish_videos(&ui, &state.lock().unwrap());
        }
    });
    ui.on_choose_folder({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = rfd::FileDialog::new()
                .set_title("Choose download folder")
                .pick_folder()
            {
                ui.set_download_folder(path.display().to_string().into());
                {
                    let mut value = state.lock().unwrap();
                    value.folder = path;
                    value.persist();
                }
                ui.set_download_error("".into());
                show_error(&ui, "Download location updated.");
            }
        }
    });
    ui.on_start_download({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_preparing_tools() {
                show_error(&ui, "Preparing download tools. Try again in a moment.");
                return;
            }
            let folder = PathBuf::from(ui.get_download_folder().to_string());
            if !folder.is_absolute() {
                show_download_error(&ui, "Choose a valid absolute download directory.");
                return;
            }
            if let Err(error) = std::fs::create_dir_all(&folder) {
                show_download_error(&ui, format!("Cannot create download directory: {error}"));
                return;
            }
            let yt_dlp = match engine::find_dependency("yt-dlp.exe") {
                Ok(path) => path,
                Err(e) => {
                    show_download_error(&ui, e);
                    return;
                }
            };
            let ffmpeg = match engine::find_dependency("ffmpeg.exe") {
                Ok(path) => path,
                Err(e) => {
                    show_download_error(&ui, e);
                    return;
                }
            };
            if let Err(error) = engine::find_dependency("deno.exe") {
                show_download_error(&ui, error);
                return;
            }
            let mode = match Mode::parse(&ui.get_mode()) {
                Ok(mode) => mode,
                Err(e) => {
                    show_download_error(&ui, e);
                    return;
                }
            };
            let quality = ui.get_quality().to_string();
            let selected = {
                let state = state.lock().unwrap();
                match &state.direct_video {
                    Some(video) => vec![video.clone()],
                    None => state
                        .videos
                        .iter()
                        .filter(|(_, selected)| *selected)
                        .map(|(video, _)| video.clone())
                        .collect(),
                }
            };
            if selected.is_empty() {
                show_download_error(&ui, "Select at least one real video before downloading.");
                return;
            }
            if selected.len() > engine::MAX_SELECTED {
                show_download_error(&ui, "Too many downloads selected.");
                return;
            }
            let added = {
                let mut value = state.lock().unwrap();
                let candidates = unqueued_videos(&value.jobs, selected, mode, &quality, &folder);
                if value.jobs.len() + candidates.len() > store::MAX_JOBS {
                    None
                } else {
                    let added = candidates.len();
                    if added > 0 {
                        value.folder = folder.clone();
                        for video in candidates {
                            value.jobs.push(Job {
                                video,
                                mode,
                                quality: quality.clone(),
                                folder: folder.clone(),
                                status: JobState::Queued,
                                percent: 0,
                                detail: "Waiting for download slot…".into(),
                                cancel: Arc::new(AtomicBool::new(false)),
                                output_files: Vec::new(),
                            });
                        }
                    }
                    // schedule() reserves all available slots and persists a
                    // single complete snapshot *before* any worker starts.
                    // An earlier save here duplicated synchronous disk IO.
                    Some(added)
                }
            };
            let Some(added) = added else {
                show_download_error(
                    &ui,
                    "Queue history is full. Finish current downloads and clear history first.",
                );
                return;
            };
            if added == 0 {
                show_download_error(&ui, "These videos are already queued or downloading.");
                return;
            }
            ui.set_download_error("".into());
            ui.set_page("queue".into());
            show_error(
                &ui,
                format!(
                    "Queued {added}. Up to {} simultaneous downloads.",
                    engine::MAX_PARALLEL
                ),
            );
            schedule(&ui, &state, yt_dlp, ffmpeg);
        }
    });
    ui.on_cancel_downloads({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut value = state.lock().unwrap();
            let changed = value
                .jobs
                .iter_mut()
                .map(cancel_job)
                .filter(|changed| *changed)
                .count();
            if changed == 0 {
                return;
            }
            let result = value.persist_checked();
            publish_tasks(&ui, &value);
            match result {
                Ok(()) => ui.set_queue_error("".into()),
                Err(error) => show_queue_error(
                    &ui,
                    format!("Cancellation requested, but could not save it for restart: {error}"),
                ),
            }
        }
    });
    ui.on_retry_queue_save({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_preparing_tools() {
                show_error(&ui, "Preparing download tools. Try again in a moment.");
                return;
            }
            if !ui.get_queue_save_failed() {
                return;
            }
            let tools = (|| {
                Ok::<_, String>((
                    engine::find_dependency("yt-dlp.exe")?,
                    engine::find_dependency("ffmpeg.exe")?,
                    engine::find_dependency("deno.exe")?,
                ))
            })();
            match tools {
                Ok((yt_dlp, ffmpeg, _)) => {
                    schedule(&ui, &state, yt_dlp, ffmpeg);
                    if !ui.get_queue_save_failed() {
                        show_error(&ui, "Download queue saved.");
                    }
                }
                Err(error) => show_queue_error(&ui, error),
            }
        }
    });
    ui.on_retry_failed({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_preparing_tools() {
                show_error(&ui, "Preparing download tools. Try again in a moment.");
                return;
            }
            let yt_dlp = match engine::find_dependency("yt-dlp.exe") {
                Ok(path) => path,
                Err(e) => {
                    show_queue_error(&ui, e);
                    return;
                }
            };
            let ffmpeg = match engine::find_dependency("ffmpeg.exe") {
                Ok(path) => path,
                Err(e) => {
                    show_queue_error(&ui, e);
                    return;
                }
            };
            let mut count = 0;
            for job in &mut state.lock().unwrap().jobs {
                if retry_job(job) {
                    count += 1;
                }
            }
            if count == 0 {
                show_error(&ui, "No failed downloads to retry.");
                return;
            }
            ui.set_queue_error("".into());
            show_error(&ui, format!("Retrying {count} failed download(s)."));
            // schedule() commits the queued/active recovery states in one
            // atomic session file before launching replacement workers.
            schedule(&ui, &state, yt_dlp, ffmpeg);
        }
    });
    ui.on_clear_finished({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut value = state.lock().unwrap();
            let removed = match clear_finished_and_commit(&mut value, &store::session_path()) {
                Ok(removed) => removed,
                Err(error) => {
                    show_queue_error(&ui, error);
                    return;
                }
            };
            publish_tasks(&ui, &value);
            ui.set_queue_error("".into());
            show_error(&ui, format!("Cleared {removed} finished download records."));
        }
    });
    ui.on_cancel_job({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let mut value = state.lock().unwrap();
            if let Some(job) = usize::try_from(index)
                .ok()
                .and_then(|i| value.jobs.get_mut(i))
            {
                if cancel_job(job) {
                    let result = value.persist_checked();
                    publish_tasks(&ui, &value);
                    match result {
                        Ok(()) => ui.set_queue_error("".into()),
                        Err(error) => show_queue_error(
                            &ui,
                            format!(
                                "Cancellation requested, but could not save it for restart: {error}"
                            ),
                        ),
                    }
                }
            }
        }
    });
    ui.on_retry_job({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_preparing_tools() {
                show_error(&ui, "Preparing download tools. Try again in a moment.");
                return;
            }
            let yt = match engine::find_dependency("yt-dlp.exe") {
                Ok(path) => path,
                Err(error) => {
                    show_queue_error(&ui, error);
                    return;
                }
            };
            let ffmpeg = match engine::find_dependency("ffmpeg.exe") {
                Ok(path) => path,
                Err(error) => {
                    show_queue_error(&ui, error);
                    return;
                }
            };
            {
                let mut value = state.lock().unwrap();
                if !usize::try_from(index)
                    .ok()
                    .and_then(|i| value.jobs.get_mut(i))
                    .is_some_and(retry_job)
                {
                    return;
                }
                // The scheduler persists this retry before starting it.
            }
            ui.set_queue_error("".into());
            schedule(&ui, &state, yt, ffmpeg);
        }
    });
    ui.on_open_job_folder({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let folder = {
                let value = state.lock().unwrap();
                usize::try_from(index)
                    .ok()
                    .and_then(|i| value.jobs.get(i))
                    .filter(|job| job.status == JobState::Completed)
                    .map(|job| (job.folder.clone(), job.output_files.clone()))
            };
            let Some((folder, outputs)) = folder else {
                return;
            };
            if !folder.is_dir() {
                show_queue_error(&ui, "The download folder is no longer available.");
                return;
            }
            let mut explorer = std::process::Command::new("explorer.exe");
            if outputs.is_empty() {
                explorer.arg(&folder);
            } else {
                let Some(file) = existing_download_output(&folder, &outputs) else {
                    show_queue_error(&ui, "The downloaded file was moved or deleted.");
                    return;
                };
                select_in_explorer(&mut explorer, &file);
            }
            if let Err(error) = explorer.spawn() {
                show_queue_error(&ui, format!("Could not open folder: {error}"));
            } else if !ui.get_queue_save_failed() {
                ui.set_queue_error("".into());
            }
        }
    });

    publish(&ui, &state.lock().unwrap());
    ui.invoke_request_thumbnails();
    // A deterministic active-transfer UI fixture has no network or filesystem
    // effects. It exists only for screenshot review in isolated smoke sessions.
    if std::env::var("YTD_UI_SMOKE_PREVIEW").as_deref() == Ok("1")
        && std::env::var("YTD_UI_SMOKE_ACTIVE").as_deref() == Ok("1")
    {
        let tasks = ui.get_tasks();
        if let Some(mut row) = tasks.row_data(0) {
            row.state = "Downloading".into();
            row.progress = 47;
            row.detail = "2.8 MiB/s · 00:22 remaining".into();
            tasks.set_row_data(0, row);
            ui.set_pending_items(1);
            ui.set_queue_count("3 total · 1 active · 1 completed · 1 failed".into());
        }
    }
    // Keep cache verification and extraction off the UI thread. No restored
    // job can start before the entire runtime has passed integrity checks.
    let weak = ui.as_weak();
    let startup_state = Arc::downgrade(&state);
    std::thread::spawn(move || {
        let tools = (|| {
            let yt = engine::find_dependency("yt-dlp.exe")?;
            let ffmpeg = engine::find_dependency("ffmpeg.exe")?;
            engine::find_dependency("deno.exe")?;
            Ok::<_, String>((yt, ffmpeg))
        })();
        let _ = slint::invoke_from_event_loop(move || {
            let (Some(ui), Some(state)) = (weak.upgrade(), startup_state.upgrade()) else {
                return;
            };
            ui.set_preparing_tools(false);
            match tools {
                Err(error) => show_error(&ui, error),
                Ok((yt, ffmpeg)) => {
                    if std::env::var("YTD_UI_SMOKE_PREVIEW").as_deref() != Ok("1")
                        && state
                            .lock()
                            .unwrap()
                            .jobs
                            .iter()
                            .any(|j| j.status == JobState::Queued)
                    {
                        schedule(&ui, &state, yt, ffmpeg);
                    }
                }
            }
        });
    });
    // On Windows, requesting a native size before show() can be overwritten
    // during the first winit layout pass. Apply the size after creating the
    // OS window, before entering the Slint event loop.
    ui.show()?;
    // Fit the initial window to smaller laptop displays; resizing, maximize
    // and true fullscreen remain available afterwards.
    #[cfg(windows)]
    let start_size = {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
        };
        // SAFETY: GetSystemMetrics is read-only with valid predefined indices.
        let (screen_w, screen_h) =
            unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        slint::PhysicalSize::new(
            1180u32.min((screen_w - 40).max(880) as u32),
            800u32.min((screen_h - 100).max(625) as u32),
        )
    };
    #[cfg(not(windows))]
    let start_size = slint::PhysicalSize::new(1180, 800);
    ui.window().set_size(start_size);
    match std::env::var("YTD_UI_SMOKE_WINDOW_MODE").as_deref() {
        Ok("maximized") => {
            ui.window().set_maximized(true);
            ui.set_maximized_active(true);
        }
        Ok("fullscreen") => {
            ui.window().set_fullscreen(true);
            ui.set_fullscreen_active(true);
        }
        Ok("compact") => {
            ui.window().set_size(slint::PhysicalSize::new(930, 660));
        }
        Ok("minimum") => {
            ui.window().set_size(slint::PhysicalSize::new(880, 625));
        }
        _ => {}
    }
    ui.run()?;
    Ok(())
}

#[cfg(test)]
mod ui_state_tests {
    use super::*;
    #[test]
    fn transport_pressure_reduces_work_and_success_recovers_gradually() {
        assert_eq!(fragment_limit(1, 0), 8);
        assert_eq!(fragment_limit(3, 0), 2);
        let pressure = next_pressure(0, Some("ERROR: HTTP Error 429"));
        assert_eq!(pressure, 2);
        assert_eq!(fragment_limit(1, pressure), 1);
        assert_eq!(next_pressure(pressure, Some("Private video")), 2);
        assert_eq!(next_pressure(pressure, None), 1);
        assert_eq!(next_pressure(1, None), 0);
    }

    #[test]
    fn recent_channels_expire_and_refresh_without_growing() {
        let mut recent = RecentChannels::default();
        for n in 0..5 {
            recent.insert(n.to_string(), (n.to_string(), vec![], false));
        }
        assert!(recent.get("0").is_none());
        recent.insert("4".into(), ("Updated".into(), vec![], true));
        assert_eq!(recent.0.len(), 4);
        assert_eq!(recent.get("4").unwrap().0, "Updated");
        recent.0[0].1 -= std::time::Duration::from_secs(61);
        assert!(recent.get("4").is_none());
    }

    fn init_ui_testing() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(i_slint_backend_testing::init_integration_test_with_system_time);
    }
    #[test]
    fn christmas_uses_normal_theme_callbacks_and_saves_motion_preference() {
        // Thread-local backend: avoid coupling to the app-wide event-loop tests.
        i_slint_backend_testing::init_no_event_loop();
        let ui = MainWindow::new().unwrap();
        let state = Arc::new(Mutex::new(State {
            theme: "red".into(),
            ..State::default()
        }));
        let snapshots = Rc::new(std::cell::RefCell::new(Vec::new()));
        let saved = snapshots.clone();
        register_appearance(&ui, &state, move |state| {
            saved.borrow_mut().push(state.snapshot())
        });
        assert_eq!(ui.get_theme(), "red");
        ui.invoke_change_theme("christmas".into());
        assert_eq!(ui.get_theme(), "christmas");
        ui.invoke_change_winter_motion(false);
        assert!(!ui.get_winter_motion());
        assert!(snapshots.borrow()[1].snow_disabled);
        assert!(snapshots.borrow()[1].christmas_theme);
        assert_eq!(snapshots.borrow()[1].theme, "red");
        ui.invoke_change_theme("mono".into());
        assert_eq!(ui.get_theme(), "mono");
        assert!(!snapshots.borrow()[2].christmas_theme);
        assert_eq!(snapshots.borrow()[2].theme, "mono");
        // Re-selecting an active appearance should not encode and save the queue.
        for _ in 0..5 {
            ui.invoke_change_theme("mono".into());
            ui.invoke_change_winter_motion(false);
        }
        ui.invoke_change_theme("invalid".into());
        assert_eq!(snapshots.borrow().len(), 3);
        assert!(!ui.get_winter_motion());
        // A style painted by an independent caller should still be corrected
        // by reselecting the persisted preference, without another disk write.
        ui.set_theme("red".into());
        ui.invoke_change_theme("mono".into());
        assert_eq!(ui.get_theme(), "mono");
        assert_eq!(snapshots.borrow().len(), 3);
    }

    #[test]
    fn holding_enter_does_not_reactivate_a_focused_navigation_tab() {
        use slint::platform::{Key, WindowEvent};
        i_slint_backend_testing::init_no_event_loop();
        let ui = MainWindow::new().unwrap();
        ui.set_theme("christmas".into());
        ui.set_page("library".into());
        ui.show().unwrap();
        let window = ui.window();
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        for _ in 0..2 {
            window.dispatch_event(WindowEvent::KeyPressed {
                text: Key::Tab.into(),
            });
            window.dispatch_event(WindowEvent::KeyReleased {
                text: Key::Tab.into(),
            });
        }
        window.dispatch_event(WindowEvent::KeyPressed {
            text: Key::Return.into(),
        });
        assert_eq!(ui.get_page(), "setup");
        ui.set_page("library".into());
        window.dispatch_event(WindowEvent::KeyPressRepeated {
            text: Key::Return.into(),
        });
        assert_eq!(ui.get_page(), "library");
        window.dispatch_event(WindowEvent::KeyReleased {
            text: Key::Return.into(),
        });
        window.dispatch_event(WindowEvent::KeyPressed {
            text: Key::Return.into(),
        });
        assert_eq!(ui.get_page(), "setup");
    }

    fn video(id: &str, title: &str) -> Video {
        Video {
            id: id.to_string(),
            title: title.to_string(),
            duration: "1:30".to_string(),
            uploaded: String::new(),
        }
    }

    fn display_row(id: &str, title: &str, selected: bool) -> VideoRow {
        VideoRow {
            id: id.into(),
            title: title.into(),
            title_long: false,
            detail: "1:30".into(),
            secondary: "Creator".into(),
            thumbnail: slint::Image::default(),
            selected,
        }
    }

    #[test]
    fn thumbnail_from_visible_row_is_reused_without_reopening_a_path() {
        let mut row = display_row("abcdefghijk", "Cached", true);
        row.thumbnail = slint::Image::from_rgba8(slint::SharedPixelBuffer::new(7, 3));
        let model: ModelRc<VideoRow> = ModelRc::from(Rc::new(VecModel::from(vec![row])));
        let images = existing_video_thumbnails(&model);
        let reused = thumbnail_for_video("abcdefghijk", &images);
        assert_eq!(reused.size().width, 7);
        assert_eq!(reused.size().height, 3);
        assert_eq!(thumbnail_for_video("invalid", &images).size().width, 0);
    }

    #[test]
    fn identical_video_rows_skip_update_but_selection_and_metadata_changes_do_not() {
        let mut original = display_row("abcdefghijk", "Original", false);
        original.thumbnail = slint::Image::from_rgba8(slint::SharedPixelBuffer::new(7, 3));
        let mut refreshed = original.clone();
        assert!(video_row_unchanged(&original, &refreshed));
        refreshed.selected = true;
        assert!(!video_row_unchanged(&original, &refreshed));
        refreshed = original.clone();
        refreshed.title = "Updated".into();
        assert!(!video_row_unchanged(&original, &refreshed));
        refreshed = original.clone();
        refreshed.detail = "2:31".into();
        assert!(!video_row_unchanged(&original, &refreshed));
        refreshed = original.clone();
        refreshed.secondary = "Published now".into();
        assert!(!video_row_unchanged(&original, &refreshed));
        refreshed = original.clone();
        refreshed.id = "pqrstuvwxyz".into();
        assert!(!video_row_unchanged(&original, &refreshed));
        // A changed-ID thumbnail callback can replace the existing image
        // independently of search, and the refresh path must reuse it.
        let mut refreshed = original.clone();
        refreshed.thumbnail = slint::Image::from_rgba8(slint::SharedPixelBuffer::new(9, 2));
        assert!(video_row_unchanged(&original, &refreshed));
    }

    fn task_row(job_index: i32) -> TaskRow {
        TaskRow {
            job_index,
            has_output: false,
            title: format!("Video {job_index}").into(),
            title_long: false,
            thumbnail: slint::Image::default(),
            detail: "Preparing download  ·  1:30".into(),
            metadata: "Video  ·  Best quality".into(),
            progress: 0,
            state: "Downloading".into(),
        }
    }

    fn queue_fixture(size: usize) -> State {
        State {
            jobs: (0..size)
                .map(|i| Job {
                    video: video(&format!("{i:011}"), "Queued download"),
                    mode: Mode::Video,
                    quality: "720".into(),
                    folder: PathBuf::from(r"D:\Downloads"),
                    status: if i < 3 {
                        JobState::Active
                    } else {
                        JobState::Queued
                    },
                    percent: 0,
                    detail: "Waiting".into(),
                    cancel: Arc::new(AtomicBool::new(false)),
                    output_files: Vec::new(),
                })
                .collect(),
            active: size.min(3),
            ..State::default()
        }
    }

    #[test]
    fn scheduler_never_launches_unpersisted_jobs_and_rolls_back_failed_reservations() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("schedule-failed-save-{}", std::process::id()));
        let session = root.join("session.json");
        std::fs::create_dir_all(&session).unwrap();
        for (size, existing_active, slots) in [(10usize, 0usize, 1usize), (100, 1, 3), (1000, 2, 3)]
        {
            let mut state = queue_fixture(size);
            state.theme = "red".into();
            state.folder = PathBuf::from(r"D:\Downloads");
            state.active = existing_active;
            for (index, job) in state.jobs.iter_mut().enumerate() {
                job.status = if index < existing_active {
                    JobState::Active
                } else {
                    JobState::Queued
                };
                job.detail = format!("Original detail {index}");
            }
            let before = state
                .jobs
                .iter()
                .map(|job| (job.status, job.detail.clone()))
                .collect::<Vec<_>>();
            // Previously schedule() ignored precisely this save error, then
            // spawned up to three download processes despite no recovery file.
            assert!(reserve_and_commit_jobs(&mut state, &session, slots).is_err());
            assert_eq!(state.active, existing_active);
            assert_eq!(
                state
                    .jobs
                    .iter()
                    .map(|job| (job.status, job.detail.clone()))
                    .collect::<Vec<_>>(),
                before
            );
            assert!(std::fs::read_dir(&root)
                .unwrap()
                .all(|entry| entry.unwrap().path() == session));
            std::fs::remove_dir(&session).unwrap();
            let resumed = reserve_and_commit_jobs(&mut state, &session, slots).unwrap();
            assert_eq!(resumed.len(), slots - existing_active);
            assert_eq!(state.active, slots);
            std::fs::remove_file(&session).unwrap();
            std::fs::create_dir(&session).unwrap();
        }
        std::fs::remove_dir(&session).unwrap();
        std::fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn scheduler_commits_exactly_the_reserved_slots_before_launch() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("schedule-committed-{}", std::process::id()));
        let session = root.join("session.json");
        for (size, parallel) in [(10usize, 1usize), (100, 3), (1000, 3)] {
            let mut state = queue_fixture(size);
            state.theme = "red".into();
            state.folder = PathBuf::from(r"D:\Downloads");
            state.active = 0;
            for (index, job) in state.jobs.iter_mut().enumerate() {
                job.status = if index % 17 == 0 {
                    JobState::Failed
                } else {
                    JobState::Queued
                };
                job.detail = "Waiting for slot".into();
            }
            let started = reserve_and_commit_jobs(&mut state, &session, parallel).unwrap();
            assert_eq!(started.len(), parallel);
            assert_eq!(state.active, parallel);
            let saved = store::load(&session).unwrap().unwrap();
            assert_eq!(saved.jobs.len(), size);
            for (index, job) in saved.jobs.iter().enumerate() {
                let expected = if started.iter().any(|item| item.0 == index) {
                    store::SavedJobStatus::Queued // load() safely requeues Active
                } else if index % 17 == 0 {
                    store::SavedJobStatus::Failed
                } else {
                    store::SavedJobStatus::Queued
                };
                assert_eq!(job.state, expected);
                if started.iter().any(|item| item.0 == index) {
                    assert!(job.detail.contains("Resuming after application restart"));
                }
            }
        }
        std::fs::remove_file(&session).unwrap();
        std::fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn clear_history_is_atomic_with_save_and_never_loses_memory_on_failure() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("clear-transaction-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let session = root.join("session.json");
        std::fs::create_dir(&session).unwrap();
        for size in [10usize, 100, 1000] {
            let mut state = queue_fixture(size);
            state.theme = "red".into();
            state.folder = PathBuf::from(r"D:\Downloads");
            state.active = 0;
            for job in &mut state.jobs {
                job.status = JobState::Completed;
            }
            state.jobs[1].status = JobState::Failed;
            state.jobs[2].status = JobState::Cancelled;
            let original = state.jobs.iter().map(|job| job.status).collect::<Vec<_>>();
            assert!(clear_finished_and_commit(&mut state, &session).is_err());
            assert_eq!(
                state.jobs.iter().map(|job| job.status).collect::<Vec<_>>(),
                original
            );
        }
        std::fs::remove_dir(&session).unwrap();
        for size in [10usize, 100, 1000] {
            let mut state = queue_fixture(size);
            state.theme = "red".into();
            state.folder = PathBuf::from(r"D:\Downloads");
            state.active = 0;
            for job in &mut state.jobs {
                job.status = JobState::Completed;
            }
            state.jobs[1].status = JobState::Failed;
            assert_eq!(
                clear_finished_and_commit(&mut state, &session).unwrap(),
                size
            );
            assert!(state.jobs.is_empty());
            assert!(store::load(&session).unwrap().unwrap().jobs.is_empty());
        }
        std::fs::remove_file(&session).unwrap();
        std::fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn clear_history_refuses_active_and_queued_downloads_without_mutating() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("clear-busy-{}", std::process::id()));
        let session = root.join("session.json");
        let mut state = queue_fixture(100);
        state.theme = "red".into();
        state.folder = PathBuf::from(r"D:\Downloads");
        let original = state.jobs.len();
        assert!(clear_finished_and_commit(&mut state, &session).is_err());
        assert_eq!(state.jobs.len(), original);
        assert!(!session.exists());
        state.active = 0;
        for job in &mut state.jobs {
            job.status = JobState::Completed;
        }
        state.jobs[7].status = JobState::Queued;
        assert!(clear_finished_and_commit(&mut state, &session).is_err());
        assert!(!session.exists());
    }

    #[test]
    fn completion_updates_only_changed_rows_and_handles_filtered_membership() {
        init_ui_testing();
        let ui = MainWindow::new().unwrap();
        let mut state = queue_fixture(1000);
        ui.set_queue_filter("all".into());
        publish_tasks(&ui, &state);
        let before = ui.get_tasks();
        state.jobs[0].status = JobState::Completed;
        state.jobs[0].percent = 100;
        state.jobs[0].detail = "Saved successfully".into();
        state.jobs[3].status = JobState::Active;
        publish_scheduled_changes(&ui, &state, 0, &[3]);
        let after = ui.get_tasks();
        assert_eq!(after.row_count(), 1000);
        assert_eq!(after.row_data(999).unwrap().state.as_str(), "Completed");
        assert_eq!(after.row_data(996).unwrap().state.as_str(), "Downloading");
        assert_eq!(after.row_data(500).unwrap().state.as_str(), "Queued");
        assert_eq!(after.row_data(999).unwrap().progress, 100);
        assert_eq!(before.row_data(999).unwrap().state.as_str(), "Completed");
        ui.set_queue_filter("active".into());
        publish_tasks(&ui, &state);
        assert_eq!(ui.get_tasks().row_count(), 999);
        let active_model = ui.get_tasks();
        state.jobs[1].status = JobState::Completed;
        publish_scheduled_changes(&ui, &state, 1, &[]);
        assert_eq!(ui.get_tasks().row_count(), 998);
        assert!(ui.get_tasks().row_data(997).is_some());
        assert_eq!(ui.get_tasks(), active_model);
        ui.set_queue_filter("completed".into());
        publish_tasks(&ui, &state);
        let completed_model = ui.get_tasks();
        state.jobs[2].status = JobState::Completed;
        publish_scheduled_changes(&ui, &state, 2, &[]);
        assert_eq!(ui.get_tasks(), completed_model);
        assert_eq!(ui.get_tasks().row_count(), 3);
        assert_eq!(ui.get_tasks().row_data(0).unwrap().job_index, 2);
        assert_eq!(ui.get_tasks().row_data(2).unwrap().job_index, 0);
        ui.set_queue_filter("failed".into());
        publish_tasks(&ui, &state);
        let failed_model = ui.get_tasks();
        state.jobs[3].status = JobState::Failed;
        publish_scheduled_changes(&ui, &state, 3, &[]);
        assert_eq!(ui.get_tasks(), failed_model);
        assert_eq!(ui.get_tasks().row_count(), 1);
        assert_eq!(ui.get_tasks().row_data(0).unwrap().job_index, 3);
        ui.set_queue_filter("active".into());
        publish_tasks(&ui, &state);
        let before_cancel = ui.get_tasks().row_count();
        state.jobs[4].status = JobState::Cancelled;
        publish_scheduled_changes(&ui, &state, 4, &[]);
        assert_eq!(ui.get_tasks().row_count(), before_cancel - 1);
        // Slint binds the testing platform to its first test thread. Exercise
        // search model identity in this same test instead of initializing a
        // second platform from another concurrently scheduled Rust test.
        verify_search_model_identity();
    }

    #[test]
    #[ignore = "offline 10/100/1000-row completion UI benchmark"]
    fn benchmark_queue_completion_ui_refresh() {
        init_ui_testing();
        let ui = MainWindow::new().unwrap();
        ui.set_queue_filter("all".into());
        for size in [10usize, 100, 1000] {
            let mut state = queue_fixture(size);
            publish_tasks(&ui, &state);
            state.jobs[0].status = JobState::Completed;
            state.jobs[0].percent = 100;
            state.jobs[3].status = JobState::Active;
            let iterations = if size == 1000 { 50 } else { 200 };
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                publish_tasks(&ui, &state);
            }
            let old = started.elapsed();
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                publish_scheduled_changes(&ui, &state, 0, &[3]);
            }
            let new = started.elapsed();
            println!(
                "Queue-completion UI size={size} iterations={iterations}: rebuild={old:?}, incremental={new:?}, ratio={:.2}x",
                old.as_secs_f64() / new.as_secs_f64()
            );
            assert_eq!(ui.get_tasks().row_count(), size);
        }
    }

    #[test]
    #[ignore = "offline before/after benchmark of filtered queue lifecycle changes"]
    fn benchmark_filtered_queue_lifecycle() {
        init_ui_testing();
        let old_ui = MainWindow::new().unwrap();
        let new_ui = MainWindow::new().unwrap();
        for size in [100usize, 1000] {
            for filter in ["active", "completed", "failed"] {
                let mut state = queue_fixture(size);
                old_ui.set_queue_filter(filter.into());
                new_ui.set_queue_filter(filter.into());
                publish_tasks(&old_ui, &state);
                publish_tasks(&new_ui, &state);
                let transitions = 30;
                let mut old_samples = Vec::with_capacity(transitions);
                let mut new_samples = Vec::with_capacity(transitions);
                for i in 0..transitions {
                    state.jobs[i].status = if filter == "failed" {
                        JobState::Failed
                    } else {
                        JobState::Completed
                    };
                    state.jobs[i].detail = "Finished".into();
                    state.jobs[i].percent = 100;
                    state.jobs[i + 3].status = JobState::Active;
                    let started = std::time::Instant::now();
                    publish_tasks(&old_ui, &state);
                    old_samples.push(started.elapsed().as_micros());
                    let started = std::time::Instant::now();
                    publish_scheduled_changes(&new_ui, &state, i, &[i + 3]);
                    new_samples.push(started.elapsed().as_micros());
                    let old_rows = old_ui.get_tasks();
                    let new_rows = new_ui.get_tasks();
                    assert_eq!(old_rows.row_count(), new_rows.row_count());
                    for (previous, current) in old_rows.iter().zip(new_rows.iter()) {
                        assert_eq!(previous.job_index, current.job_index);
                        assert_eq!(previous.state, current.state);
                        assert_eq!(previous.progress, current.progress);
                        assert_eq!(previous.detail, current.detail);
                    }
                }
                old_samples.sort_unstable();
                new_samples.sort_unstable();
                println!(
                    "filtered completion rows={size} filter={filter} events={transitions}: baseline_p50={}us baseline_p95={}us targeted_p50={}us targeted_p95={}us ratio={:.1}x",
                    old_samples[transitions/2], old_samples[transitions*95/100],
                    new_samples[transitions/2], new_samples[transitions*95/100],
                    old_samples[transitions/2] as f64 / new_samples[transitions/2].max(1) as f64
                );
            }
        }
    }

    #[test]
    #[ignore = "offline queue completion: two saves plus rebuild versus one save and targeted UI"]
    fn benchmark_queue_completion_with_persistence() {
        init_ui_testing();
        let ui = MainWindow::new().unwrap();
        ui.set_queue_filter("all".into());
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("offline-bench-queue");
        std::fs::create_dir_all(&root).unwrap();
        for (size, iterations) in [(10usize, 15usize), (100, 12), (1000, 8)] {
            let mut state = queue_fixture(size);
            state.theme = "red".into();
            state.folder = PathBuf::from(r"D:\Downloads");
            state.jobs[0].status = JobState::Completed;
            state.jobs[0].percent = 100;
            state.jobs[3].status = JobState::Active;
            let snapshot = state.snapshot();
            let path = root.join(format!("completion-{size}-{}.json", std::process::id()));
            // Warm filesystem and the Slint model before timed comparisons.
            store::save(&path, &snapshot).unwrap();
            publish_tasks(&ui, &state);
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                store::save(&path, &snapshot).unwrap();
                store::save(&path, &snapshot).unwrap();
                publish_tasks(&ui, &state);
            }
            let previous = started.elapsed();
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                store::save(&path, &snapshot).unwrap();
                publish_scheduled_changes(&ui, &state, 0, &[3]);
            }
            let optimized = started.elapsed();
            println!(
                "Completion persistence+UI queue={size} iterations={iterations}: old={previous:?}, new={optimized:?}, ratio={:.2}x",
                previous.as_secs_f64() / optimized.as_secs_f64()
            );
            assert_eq!(ui.get_tasks().row_count(), size);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    #[ignore = "offline new queued/start and retry commits including real atomic session writes"]
    fn benchmark_queue_start_retry_single_commit() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("offline-bench-start-commit");
        std::fs::create_dir_all(&root).unwrap();
        for size in [10usize, 100, 1000] {
            for parallel in [1usize, 3] {
                let mut state = queue_fixture(size);
                state.theme = "red".into();
                state.folder = PathBuf::from(r"D:\Downloads");
                state.active = parallel;
                for (index, job) in state.jobs.iter_mut().enumerate() {
                    job.status = if index < parallel {
                        JobState::Active
                    } else if index % 11 == 0 {
                        JobState::Failed
                    } else {
                        JobState::Queued
                    };
                }
                let snapshot = state.snapshot();
                let path = root.join(format!("launch-{size}-{parallel}.json"));
                store::save(&path, &snapshot).unwrap();
                let iterations = if size == 1000 { 20 } else { 30 };
                let mut old = Vec::with_capacity(iterations);
                let mut revised = Vec::with_capacity(iterations);
                for _ in 0..iterations {
                    let start = std::time::Instant::now();
                    store::save(&path, &snapshot).unwrap();
                    store::save(&path, &snapshot).unwrap();
                    old.push(start.elapsed().as_micros());
                    let start = std::time::Instant::now();
                    store::save(&path, &snapshot).unwrap();
                    revised.push(start.elapsed().as_micros());
                }
                old.sort_unstable();
                revised.sort_unstable();
                let restored = store::load(&path).unwrap().unwrap();
                assert_eq!(restored.jobs.len(), size);
                assert_eq!(restored.jobs[0].state, store::SavedJobStatus::Queued);
                assert_eq!(restored.jobs[parallel].state, snapshot.jobs[parallel].state);
                println!(
                    "start/retry commit queue={size} active={parallel} serialized_bytes={} p50_old={}us p95_old={}us p50_single={}us p95_single={}us ratio={:.2}x",
                    std::fs::metadata(&path).unwrap().len(),
                    old[iterations / 2], old[iterations * 95 / 100],
                    revised[iterations / 2], revised[iterations * 95 / 100],
                    old[iterations/2] as f64 / revised[iterations/2].max(1) as f64
                );
                std::fs::remove_file(&path).unwrap();
            }
        }
    }

    #[test]
    fn progress_updates_one_filtered_task_without_rebuilding_queue_model() {
        // Rows are displayed newest-first and filters can remove intervening
        // job indices. The lookup must use the stable original job index.
        let backing = Rc::new(VecModel::from(vec![task_row(9), task_row(3)]));
        let model = ModelRc::from(backing.clone());
        assert!(set_task_row_progress(&model, 3, 52, "3.2 MiB/s", "1:30"));
        assert_eq!(backing.row_count(), 2);
        assert_eq!(backing.row_data(0).unwrap().progress, 0);
        let updated = backing.row_data(1).unwrap();
        assert_eq!(updated.progress, 52);
        assert_eq!(updated.detail.as_str(), "3.2 MiB/s  ·  1:30");
        assert_eq!(updated.metadata.as_str(), "Video  ·  Best quality");
        assert_eq!(updated.state.as_str(), "Downloading");
        assert!(!set_task_row_progress(&model, 5, 90, "missing", "2:00"));
        assert_eq!(backing.row_data(0).unwrap().progress, 0);
        assert_eq!(backing.row_data(1).unwrap().progress, 52);
    }

    #[test]
    fn progress_binary_search_handles_sparse_filtered_queue_and_missing_jobs() {
        let backing = Rc::new(VecModel::from(vec![
            task_row(999),
            task_row(721),
            task_row(333),
            task_row(1),
        ]));
        let model = ModelRc::from(backing.clone());
        for (index, position) in [(999, 0), (721, 1), (333, 2), (1, 3)] {
            assert!(set_task_row_progress(&model, index, 64, "fast", "1:00"));
            assert_eq!(backing.row_data(position).unwrap().progress, 64);
        }
        for absent in [0, 2, 334, 720, 722, 1000] {
            assert!(!set_task_row_progress(&model, absent, 90, "absent", "1:00"));
        }
        for position in 0..backing.row_count() {
            let row = backing.row_data(position).unwrap();
            assert_eq!(row.progress, 64);
            assert_eq!(row.detail.as_str(), "fast  ·  1:00");
        }
    }

    #[test]
    fn thumbnail_refresh_preserves_existing_models_selection_and_metadata() {
        let original_rows = Rc::new(VecModel::from(vec![
            display_row("abcdefghijk", "First title", false),
            display_row("pqrstuvwxyz", "Second title", true),
        ]));
        let selected_rows = Rc::new(VecModel::from(vec![display_row(
            "pqrstuvwxyz",
            "Second title",
            true,
        )]));
        let model = ModelRc::from(original_rows.clone());
        let selected = ModelRc::from(selected_rows.clone());
        let updated_image = slint::Image::from_rgba8(slint::SharedPixelBuffer::new(2, 2));
        let changed = std::collections::HashMap::from([("pqrstuvwxyz".into(), updated_image)]);
        apply_thumbnail_images(&[model.clone(), selected.clone()], &changed);
        assert_eq!(original_rows.row_count(), 2);
        let unchanged = original_rows.row_data(0).unwrap();
        assert_eq!(unchanged.thumbnail.size().width, 0);
        assert!(!unchanged.selected);
        let changed_main = original_rows.row_data(1).unwrap();
        assert_eq!(changed_main.thumbnail.size().width, 2);
        assert_eq!(changed_main.title.as_str(), "Second title");
        assert!(changed_main.selected);
        let changed_selected = selected_rows.row_data(0).unwrap();
        assert_eq!(changed_selected.thumbnail.size().width, 2);
        assert_eq!(changed_selected.title.as_str(), "Second title");
    }

    #[test]
    #[ignore = "offline benchmark of full visible list refresh versus six thumbnail rows"]
    fn benchmark_visible_thumbnail_refresh() {
        init_ui_testing();
        let ui = MainWindow::new().unwrap();
        let state = State {
            videos: (0..1000)
                .map(|index| {
                    (
                        video(&format!("{index:011}"), "A selected channel video"),
                        index % 50 == 0,
                    )
                })
                .collect(),
            ..State::default()
        };
        publish_videos(&ui, &state);
        let changed = (0..6)
            .map(|index| {
                (
                    format!("{index:011}"),
                    slint::Image::from_rgba8(slint::SharedPixelBuffer::new(2, 2)),
                )
            })
            .collect::<std::collections::HashMap<_, _>>();
        let iterations = 30;
        let started = std::time::Instant::now();
        for _ in 0..iterations {
            publish_videos(&ui, &state);
        }
        let full_refresh = started.elapsed();
        let videos = ui.get_videos();
        let selected = ui.get_selected_videos();
        let started = std::time::Instant::now();
        for _ in 0..iterations {
            apply_thumbnail_images(&[videos.clone(), selected.clone()], &changed);
        }
        let targeted = started.elapsed();
        println!(
            "Thumbnail UI update: {iterations} batches of 6 new thumbnails / 1000 video rows: full refresh {full_refresh:?}, targeted update {targeted:?}, ratio {:.1}x",
            full_refresh.as_secs_f64() / targeted.as_secs_f64()
        );
        assert!(targeted < full_refresh);
        assert_eq!(videos.row_count(), 1000);
        assert_eq!(selected.row_count(), 20);
    }

    #[test]
    #[ignore = "offline UI search benchmark: unnecessary queue model rebuild"]
    fn benchmark_video_search_queue_rebuild() {
        init_ui_testing();
        let ui = MainWindow::new().unwrap();
        for size in [10usize, 100, 1000] {
            let state = State {
                videos: (0..size)
                    .map(|i| {
                        (
                            video(&format!("{i:011}"), "Example channel video"),
                            i % 20 == 0,
                        )
                    })
                    .collect(),
                jobs: (0..size)
                    .map(|i| Job {
                        video: video(&format!("{i:011}"), "Queued download"),
                        mode: Mode::Video,
                        quality: "720".into(),
                        folder: PathBuf::from(r"D:\Downloads"),
                        status: if i % 3 == 0 {
                            JobState::Completed
                        } else {
                            JobState::Queued
                        },
                        percent: 0,
                        detail: "Waiting".into(),
                        cancel: Arc::new(AtomicBool::new(false)),
                        output_files: Vec::new(),
                    })
                    .collect(),
                ..State::default()
            };
            let iterations = if size == 1000 { 15 } else { 40 };
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                publish(&ui, &state);
            }
            let full = started.elapsed();
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                publish_videos(&ui, &state);
            }
            let video_only = started.elapsed();
            println!(
                "Video-search UI refresh rows={size} iterations={iterations}: old full={full:?}, videos-only={video_only:?}, ratio={:.2}x",
                full.as_secs_f64() / video_only.as_secs_f64()
            );
            assert_eq!(ui.get_tasks().row_count(), size);
            assert_eq!(ui.get_videos().row_count(), size);
        }
    }

    fn verify_search_model_identity() {
        let ui = MainWindow::new().unwrap();
        let state = State {
            videos: vec![
                (video("abcdefghijk", "Rust channel video"), true),
                (video("pqrstuvwxyz", "Music channel video"), false),
            ],
            jobs: queue_fixture(2).jobs,
            ..State::default()
        };
        publish(&ui, &state);
        let selected_model = ui.get_selected_videos();
        let queue_model = ui.get_tasks();
        let mut review_row = selected_model.row_data(0).unwrap();
        review_row.detail = "Unchanged review row".into();
        selected_model.set_row_data(0, review_row);
        ui.set_video_search("Music".into());
        publish_filtered_videos(&ui, &state);
        assert_eq!(ui.get_videos().row_count(), 1);
        assert_eq!(
            ui.get_videos().row_data(0).unwrap().id.as_str(),
            "pqrstuvwxyz"
        );
        assert_eq!(ui.get_selected_videos().row_count(), 1);
        assert_eq!(
            ui.get_selected_videos()
                .row_data(0)
                .unwrap()
                .detail
                .as_str(),
            "Unchanged review row"
        );
        assert_eq!(ui.get_tasks().row_count(), 2);
        assert_eq!(
            queue_model.row_data(0).unwrap().job_index,
            ui.get_tasks().row_data(0).unwrap().job_index
        );
    }

    #[test]
    #[ignore = "offline UI search benchmark with 100/1000 selected thumbnails"]
    fn benchmark_search_without_selected_review_rebuild() {
        init_ui_testing();
        let ui = MainWindow::new().unwrap();
        for (size, selected_step) in [(100usize, 1), (1000, 10), (1000, 1)] {
            let state = State {
                videos: (0..size)
                    .map(|i| {
                        (
                            video(&format!("{i:011}"), "Example channel video"),
                            i % selected_step == 0,
                        )
                    })
                    .collect(),
                ..State::default()
            };
            publish_videos(&ui, &state);
            let iterations = if size == 1000 { 15 } else { 40 };
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                publish_videos(&ui, &state);
            }
            let old = started.elapsed();
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                publish_filtered_videos(&ui, &state);
            }
            let new = started.elapsed();
            println!(
                "Search selected-review rows={size}, selected={}: full={old:?}, filtered-only={new:?}, ratio={:.2}x",
                size / selected_step,
                old.as_secs_f64() / new.as_secs_f64()
            );
        }
    }

    #[test]
    #[ignore = "offline 100/1000 JPEG thumbnail benchmark; requires isolated LOCALAPPDATA cache fixture"]
    fn benchmark_existing_cached_thumbnail_reuse() {
        init_ui_testing();
        let ui = MainWindow::new().unwrap();
        ui.set_video_search("".into());
        assert!(
            thumbnails::cached("00000000000").is_some(),
            "create 00000000000.jpg in an isolated LOCALAPPDATA thumbnail directory"
        );
        for (size, iterations) in [(100usize, 6usize), (1000, 3)] {
            let state = State {
                videos: (0..size)
                    .map(|i| (video(&format!("{i:011}"), "Cached thumbnail video"), false))
                    .collect(),
                ..State::default()
            };
            publish_filtered_videos(&ui, &state);
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                // Exact previous steady-state path: same row IDs and count,
                // load cached images anew and set individual VecModel rows.
                // In production the prefix-identity branch is also used for
                // repeated searches that retain the visible row membership.
                let rows = state
                    .videos
                    .iter()
                    .map(|(video, selected)| VideoRow {
                        id: video.id.clone().into(),
                        title: video.title.clone().into(),
                        title_long: false,
                        detail: video.duration.clone().into(),
                        secondary: state.channel_name.clone().into(),
                        thumbnail: thumbnails::cached(&video.id)
                            .and_then(|path| slint::Image::load_from_path(&path).ok())
                            .unwrap_or_default(),
                        selected: *selected,
                    })
                    .collect::<Vec<_>>();
                let model = ui.get_videos();
                for (index, row) in rows.into_iter().enumerate() {
                    model.set_row_data(index, row);
                }
            }
            let old = started.elapsed();
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                publish_filtered_videos(&ui, &state);
            }
            let new = started.elapsed();
            println!(
                "Cached JPEG video search rows={size} iterations={iterations}: previous={old:?}, reused-row-images={new:?}, ratio={:.2}x",
                old.as_secs_f64() / new.as_secs_f64()
            );
            assert_eq!(ui.get_videos().row_count(), size);
        }
    }

    #[test]
    #[ignore = "manual, repeatable 1,000-task queue update performance proxy"]
    fn benchmark_queue_progress_model_rebuild_vs_single_row() {
        // Conservative local proxy: model rebuilding and per-row clones only.
        // Production's old path also decoded cached images and counted jobs.
        const ROWS: i32 = 1_000;
        const UPDATES: usize = 500;
        let rows = (0..ROWS).rev().map(task_row).collect::<Vec<_>>();
        let started = std::time::Instant::now();
        for _ in 0..UPDATES {
            let model = ModelRc::from(Rc::new(VecModel::from(rows.clone())));
            std::hint::black_box(model.row_count());
        }
        let rebuild = started.elapsed();
        let model = ModelRc::from(Rc::new(VecModel::from(rows)));
        let started = std::time::Instant::now();
        for percent in 0..UPDATES {
            assert!(set_task_row_progress(
                &model,
                (ROWS - 1) as usize,
                (percent % 101) as i32,
                "3.2 MiB/s",
                "1:30",
            ));
        }
        let targeted = started.elapsed();
        println!(
            "Queue proxy: {UPDATES} progress events, {ROWS} rows: full model rebuild {rebuild:?}, single-row updates {targeted:?}, ratio {:.1}x",
            rebuild.as_secs_f64() / targeted.as_secs_f64()
        );
    }

    #[test]
    fn selection_toggle_mutates_existing_rows_without_replacing_model_or_other_metadata() {
        let backing = Rc::new(VecModel::from(vec![
            display_row("abcdefghijk", "Gameplay upload", false),
            display_row("pqrstuvwxyz", "Different upload", true),
        ]));
        let model = ModelRc::from(backing.clone());
        assert!(set_video_row_selection(&model, "abcdefghijk", true));
        assert!(backing.row_data(0).unwrap().selected);
        assert!(backing.row_data(1).unwrap().selected);
        assert!(set_video_row_selection(&model, "abcdefghijk", false));
        assert!(!backing.row_data(0).unwrap().selected);
        assert_eq!(
            backing.row_data(0).unwrap().title.as_str(),
            "Gameplay upload"
        );
        assert_eq!(backing.row_data(0).unwrap().secondary.as_str(), "Creator");
        assert!(backing.row_data(1).unwrap().selected);
        assert_eq!(model.row_count(), 2);
    }

    #[test]
    fn filtered_model_ignores_non_visible_ids_without_replacing_visible_rows() {
        // The search callback constructs filtered rows. A change to a video
        // not displayed in the current filter must leave these rows untouched.
        let backing = Rc::new(VecModel::from(vec![display_row(
            "abcdefghijk",
            "Gameplay upload",
            false,
        )]));
        let model = ModelRc::from(backing.clone());
        assert!(!set_video_row_selection(&model, "pqrstuvwxyz", true));
        assert_eq!(backing.row_count(), 1);
        assert_eq!(backing.row_data(0).unwrap().id.as_str(), "abcdefghijk");
        assert!(!backing.row_data(0).unwrap().selected);
        assert!(set_video_row_selection(&model, "abcdefghijk", true));
        assert!(backing.row_data(0).unwrap().selected);
    }

    #[test]
    fn youtube_metadata_controls_and_long_unicode_name_do_not_break_queue_persistence() {
        let url = "https://www.youtube.com/@testedcreator/videos";
        // 4-byte characters exceed the storage's 400-byte name limit unless
        // truncated by Unicode characters; the control characters must go.
        let raw_name = format!("\0\n\t{}\u{007f}", "🦊".repeat(150));
        let video = video("abcdefghijk", "Keep this queued video");
        let mut state = State {
            theme: "red".into(),
            channel_name: "Previous creator".into(),
            channel_url: url.into(),
            folder: PathBuf::from(r"C:\Downloads"),
            videos: vec![(video.clone(), true)],
            jobs: vec![Job {
                video,
                mode: Mode::Video,
                quality: "720".into(),
                folder: PathBuf::from(r"C:\Downloads"),
                status: JobState::Queued,
                percent: 0,
                detail: "Queued".into(),
                cancel: Arc::new(AtomicBool::new(false)),
                output_files: Vec::new(),
            }],
            saved_channels: vec![store::SavedChannel {
                name: "Old pinned name".into(),
                url: url.into(),
            }],
            ..State::default()
        };
        // This is the same helper used by the production yt-dlp success path.
        let display_name = apply_loaded_channel_identity(&mut state, url, &raw_name);
        assert_eq!(display_name.chars().count(), 100);
        assert_eq!(display_name.len(), 400);
        assert!(!display_name.chars().any(char::is_control));
        assert_eq!(state.channel_name, display_name);
        assert_eq!(state.saved_channels[0].name, display_name);
        assert_eq!(state.channel_history[0].name, display_name);
        let dir = std::env::temp_dir().join(format!(
            "ycd-sanitized-channel-queue-{}",
            std::process::id()
        ));
        let path = dir.join("session.json");
        store::save(&path, &state.snapshot()).unwrap();
        let restored = store::load(&path).unwrap().unwrap();
        assert_eq!(restored.channel_name, display_name);
        assert_eq!(restored.saved_channels[0].name, display_name);
        assert_eq!(restored.channel_history[0].name, display_name);
        assert_eq!(restored.jobs.len(), 1);
        assert_eq!(restored.jobs[0].state, store::SavedJobStatus::Queued);
        assert!(restored.videos[0].selected);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn reloading_same_channel_retains_only_matching_selected_ids() {
        let old = vec![
            (video("abcdefghijk", "One"), true),
            (video("defghijklmn", "Two"), false),
        ];
        let fresh = vec![
            video("defghijklmn", "Two changed"),
            video("abcdefghijk", "One changed"),
        ];
        let restored = reconcile_videos(&old, fresh.clone(), true);
        assert!(!restored[0].1);
        assert!(restored[1].1);
        assert!(reconcile_videos(&old, fresh, false)
            .iter()
            .all(|(_, selected)| !selected));
    }

    #[test]
    fn large_channel_refresh_retains_selection_across_page_boundaries() {
        let old = (0..1000)
            .map(|index| (video(&format!("{index:011}"), "Old"), index % 7 == 0))
            .collect::<Vec<_>>();
        let incoming = (790..1000)
            .map(|index| video(&format!("{index:011}"), "Updated"))
            .collect::<Vec<_>>();
        let result = reconcile_videos(&old, incoming, true);
        assert_eq!(result.len(), 210);
        for (index, (video, selected)) in (790..1000).zip(result.iter()) {
            assert_eq!(video.id, format!("{index:011}"));
            assert_eq!(*selected, index % 7 == 0);
        }
    }

    #[test]
    #[ignore = "offline selection restoration benchmark at multiple library sizes"]
    fn benchmark_channel_selection_reconciliation() {
        for size in [10usize, 100, 1000] {
            let old = (0..size)
                .map(|index| (video(&format!("{index:011}"), "Existing"), index % 7 == 0))
                .collect::<Vec<_>>();
            let incoming = (size.saturating_sub(200)..size)
                .map(|index| video(&format!("{index:011}"), "Updated"))
                .collect::<Vec<_>>();
            let iterations = if size == 1000 { 200 } else { 1000 };
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                std::hint::black_box(
                    incoming
                        .iter()
                        .cloned()
                        .map(|video| {
                            let selected = old
                                .iter()
                                .any(|(saved, selected)| saved.id == video.id && *selected);
                            (video, selected)
                        })
                        .collect::<Vec<_>>(),
                );
            }
            let linear = started.elapsed();
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                std::hint::black_box(reconcile_videos(&old, incoming.clone(), true));
            }
            let indexed = started.elapsed();
            println!(
                "Selection reconciliation: saved={size}, incoming={}, iterations={iterations}, linear={linear:?}, indexed={indexed:?}, ratio={:.2}x",
                incoming.len(),
                linear.as_secs_f64() / indexed.as_secs_f64(),
            );
            let expected = incoming
                .iter()
                .map(|video| {
                    old.iter()
                        .any(|(saved, selected)| saved.id == video.id && *selected)
                })
                .collect::<Vec<_>>();
            assert_eq!(
                reconcile_videos(&old, incoming, true)
                    .iter()
                    .map(|(_, selected)| *selected)
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }
    #[test]
    fn bulk_selection_only_affects_visible_filtered_titles() {
        let mut rows = vec![
            (video("abcdefghijk", "Rust gameplay"), false),
            (video("defghijklmn", "Unrelated music"), true),
            (video("pqrstuvwxyz", "Rust highlights"), false),
        ];
        set_visible_selection(&mut rows, "RUST", true);
        assert!(rows.iter().all(|(_, selected)| *selected));
        set_visible_selection(&mut rows, "rust", false);
        assert!(!rows[0].1);
        assert!(rows[1].1);
        assert!(!rows[2].1);
        assert_eq!(visible_selected_count(&rows, "rust"), 0);
        assert_eq!(visible_selected_count(&rows, "music"), 1);
        assert_eq!(visible_selected_count(&rows, ""), 1);
        assert_eq!(visible_selected_count(&rows, "does not exist"), 0);
    }
    #[test]
    fn cancel_and_retry_operate_on_only_the_selected_job() {
        let mut a = Job {
            video: video("abcdefghijk", "One"),
            mode: Mode::Video,
            quality: "best".into(),
            folder: PathBuf::from(r"C:\Downloads"),
            status: JobState::Active,
            percent: 47,
            detail: "Downloading".into(),
            cancel: Arc::new(AtomicBool::new(false)),
            output_files: Vec::new(),
        };
        let mut b = Job {
            video: video("defghijklmn", "Two"),
            mode: Mode::Video,
            quality: "720".into(),
            folder: PathBuf::from(r"C:\Downloads"),
            status: JobState::Failed,
            percent: 40,
            detail: "Failure".into(),
            cancel: Arc::new(AtomicBool::new(false)),
            output_files: Vec::new(),
        };
        assert!(cancel_job(&mut a));
        assert!(a.cancel.load(Ordering::Relaxed));
        assert_eq!(a.status, JobState::Active);
        assert!(!retry_job(&mut a));
        assert!(retry_job(&mut b));
        assert_eq!(b.status, JobState::Queued);
        assert_eq!(b.percent, 0);
        assert!(!b.cancel.load(Ordering::Relaxed));
        assert!(!retry_job(&mut b));
    }

    #[test]
    fn cancelling_active_download_stays_cancelled_after_restart() {
        let make_job = |id: &str| Job {
            video: video(id, "Download"),
            mode: Mode::Video,
            quality: "720".into(),
            folder: PathBuf::from(r"C:\Downloads"),
            status: JobState::Active,
            percent: 32,
            detail: "Downloading".into(),
            cancel: Arc::new(AtomicBool::new(false)),
            output_files: Vec::new(),
        };
        let mut state = State {
            theme: "red".into(),
            folder: PathBuf::from(r"C:\Downloads"),
            jobs: vec![make_job("abcdefghijk"), make_job("defghijklmn")],
            ..State::default()
        };
        assert!(cancel_job(&mut state.jobs[0]));
        assert_eq!(state.jobs[0].status, JobState::Active);
        let snapshot = state.snapshot();
        assert_eq!(snapshot.jobs[0].state, store::SavedJobStatus::Cancelled);
        assert_eq!(snapshot.jobs[0].detail, "Cancelled by user.");
        assert_eq!(snapshot.jobs[1].state, store::SavedJobStatus::Active);

        let dir = std::env::temp_dir().join(format!("ycd-cancel-restart-{}", std::process::id()));
        let path = dir.join("session.json");
        store::save(&path, &snapshot).unwrap();
        let restored = store::load(&path).unwrap().unwrap();
        assert_eq!(restored.jobs[0].state, store::SavedJobStatus::Cancelled);
        assert_eq!(restored.jobs[1].state, store::SavedJobStatus::Queued);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn queued_duplicate_detection_includes_destination_folder() {
        let video = video("abcdefghijk", "One");
        let source = PathBuf::from(r"C:\Downloads\One");
        let other = PathBuf::from(r"C:\Downloads\Two");
        let mut job = Job {
            video: video.clone(),
            mode: Mode::Video,
            quality: "720".into(),
            folder: source.clone(),
            status: JobState::Queued,
            percent: 0,
            detail: String::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            output_files: Vec::new(),
        };
        assert!(is_pending_duplicate(
            &job,
            &video,
            Mode::Video,
            "720",
            &source
        ));
        assert!(!is_pending_duplicate(
            &job,
            &video,
            Mode::Video,
            "720",
            &other
        ));
        assert!(!is_pending_duplicate(
            &job,
            &video,
            Mode::Video,
            "1080",
            &source
        ));
        job.status = JobState::Completed;
        assert!(!is_pending_duplicate(
            &job,
            &video,
            Mode::Video,
            "720",
            &source
        ));
    }

    #[test]
    fn pending_audio_and_captions_ignore_video_quality_in_both_queue_paths() {
        let folder = PathBuf::from(r"C:\Downloads");
        let target = video("abcdefghijk", "Target");
        for mode in [Mode::Audio, Mode::Captions] {
            let jobs = (0..200)
                .map(|index| Job {
                    video: if index == 0 {
                        target.clone()
                    } else {
                        video(&format!("{index:011}"), "Unrelated")
                    },
                    mode,
                    quality: "720".into(),
                    folder: folder.clone(),
                    status: JobState::Queued,
                    percent: 0,
                    detail: String::new(),
                    cancel: Arc::new(AtomicBool::new(false)),
                    output_files: Vec::new(),
                })
                .collect::<Vec<_>>();
            let selected = jobs.iter().map(|job| job.video.clone()).collect();
            assert!(
                unqueued_videos(&jobs[..1], vec![target.clone()], mode, "1080", &folder).is_empty()
            );
            assert!(unqueued_videos(&jobs, selected, mode, "1080", &folder).is_empty());
        }
    }

    #[test]
    fn queue_capacity_counts_only_new_jobs_after_duplicate_filtering() {
        let folder = PathBuf::from(r"C:\Downloads");
        let jobs = (0..store::MAX_JOBS - 1)
            .map(|index| Job {
                video: video(&format!("{index:011}"), "Previous"),
                mode: Mode::Video,
                quality: "best".into(),
                folder: folder.clone(),
                status: if index == 0 {
                    JobState::Active
                } else {
                    JobState::Completed
                },
                percent: 0,
                detail: String::new(),
                cancel: Arc::new(AtomicBool::new(false)),
                output_files: Vec::new(),
            })
            .collect::<Vec<_>>();
        let selected = vec![
            video("00000000000", "Already active"),
            video("abcdefghijk", "New"),
        ];
        assert!(jobs.len() + selected.len() > store::MAX_JOBS);
        let candidates = unqueued_videos(&jobs, selected, Mode::Video, "best", &folder);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "abcdefghijk");
        assert_eq!(jobs.len() + candidates.len(), store::MAX_JOBS);
    }

    #[test]
    fn indexed_queue_matching_preserves_format_destination_and_status_rules() {
        let folder = PathBuf::from(r"C:\Downloads");
        let other_folder = PathBuf::from(r"C:\Other");
        let mut active = Job {
            video: video("abcdefghijk", "Existing"),
            mode: Mode::Video,
            quality: "720".into(),
            folder: folder.clone(),
            status: JobState::Active,
            percent: 30,
            detail: String::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            output_files: Vec::new(),
        };
        let selected = vec![
            video("abcdefghijk", "Existing"),
            video("pqrstuvwxyz", "New"),
        ];
        let selected_ids = |jobs: &[Job], mode, quality, path: &PathBuf| {
            unqueued_videos(jobs, selected.clone(), mode, quality, path)
                .into_iter()
                .map(|item| item.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            selected_ids(&[active], Mode::Video, "720", &folder),
            vec!["pqrstuvwxyz"]
        );
        active = Job {
            video: video("abcdefghijk", "Existing"),
            mode: Mode::Video,
            quality: "720".into(),
            folder: folder.clone(),
            status: JobState::Active,
            percent: 30,
            detail: String::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            output_files: Vec::new(),
        };
        for (mode, quality, destination, status) in [
            (Mode::Video, "1080", &folder, JobState::Active),
            (Mode::Audio, "720", &folder, JobState::Active),
            (Mode::Video, "720", &other_folder, JobState::Active),
            (Mode::Video, "720", &folder, JobState::Completed),
            (Mode::Video, "720", &folder, JobState::Cancelled),
        ] {
            active.status = status;
            assert_eq!(
                selected_ids(std::slice::from_ref(&active), mode, quality, destination),
                vec!["abcdefghijk", "pqrstuvwxyz"]
            );
        }
    }

    #[test]
    #[ignore = "manual offline 10/100/1000 job duplicate-matching comparison"]
    fn benchmark_indexed_queue_duplicate_matching() {
        let folder = PathBuf::from(r"C:\Downloads");
        for (size, iterations) in [(10usize, 1000usize), (100, 200), (1000, 20)] {
            let jobs = (0..size)
                .map(|index| Job {
                    video: video(&format!("{index:011}"), "Existing"),
                    mode: Mode::Video,
                    quality: "720".into(),
                    folder: folder.clone(),
                    status: JobState::Queued,
                    percent: 0,
                    detail: String::new(),
                    cancel: Arc::new(AtomicBool::new(false)),
                    output_files: Vec::new(),
                })
                .collect::<Vec<_>>();
            let selected = jobs.iter().map(|job| job.video.clone()).collect::<Vec<_>>();
            // The exact pre-fix matching operation, kept only as a benchmark.
            let old = |selection: Vec<Video>| {
                selection
                    .into_iter()
                    .filter(|video| {
                        !jobs.iter().any(|job| {
                            is_pending_duplicate(job, video, Mode::Video, "720", &folder)
                        })
                    })
                    .collect::<Vec<_>>()
            };
            let start = std::time::Instant::now();
            for _ in 0..iterations {
                std::hint::black_box(old(selected.clone()));
            }
            let linear = start.elapsed();
            let start = std::time::Instant::now();
            for _ in 0..iterations {
                std::hint::black_box(unqueued_videos(
                    &jobs,
                    selected.clone(),
                    Mode::Video,
                    "720",
                    &folder,
                ));
            }
            let indexed = start.elapsed();
            println!(
                "Duplicate matching {size} history + {size} selections x{iterations}: linear {linear:?}, indexed {indexed:?}, ratio {:.1}x",
                linear.as_secs_f64() / indexed.as_secs_f64()
            );
            assert_eq!(
                old(selected.clone()),
                unqueued_videos(&jobs, selected, Mode::Video, "720", &folder)
            );
        }
    }

    #[test]
    fn newer_channel_attempt_invalidates_older_generation() {
        let current = AtomicU64::new(0);
        let first = begin_channel_request(&current);
        assert_eq!(first, 1);
        // A validation failure still consumes a generation, so the prior
        // worker cannot publish an outdated result after this second click.
        let invalid_second = begin_channel_request(&current);
        assert_eq!(invalid_second, 2);
        assert_ne!(current.load(Ordering::SeqCst), first);
        assert_eq!(current.load(Ordering::SeqCst), invalid_second);
    }

    #[test]
    fn direct_video_review_uses_only_the_link_without_replacing_channel_selection() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = MainWindow::new().unwrap();
        let mut state = State {
            videos: vec![(video("abcdefghijk", "Library selection"), true)],
            ..State::default()
        };
        show_direct_video(&ui, &mut state, video("pqrstuvwxyz", "Pasted video"));
        assert!(ui.get_direct_video_setup());
        assert_eq!(ui.get_selected_items(), 1);
        assert_eq!(
            ui.get_selected_videos().row_data(0).unwrap().id,
            "pqrstuvwxyz"
        );
        assert!(state.snapshot().videos[0].selected);
        assert_eq!(state.snapshot().videos[0].video.id, "abcdefghijk");
    }

    #[test]
    fn visible_thumbnail_ranges_prioritize_old_visible_rows_over_overscan() {
        let rows = (0..240)
            .map(|index| display_row(&format!("{index:011}"), "Upload", false))
            .collect::<Vec<_>>();
        let model = ModelRc::from(Rc::new(VecModel::from(rows)));
        let expected = (225..228)
            .chain(228..232)
            .chain(223..225)
            .map(|index| format!("{index:011}"))
            .collect::<Vec<_>>();
        assert_eq!(visible_thumbnail_ids(&model, 225, 3), expected);
    }

    #[test]
    fn reveal_uses_an_existing_output_inside_the_download_folder() {
        let parent = std::env::temp_dir().join(format!("ycd-reveal-{}", std::process::id()));
        let folder = parent.join("chosen");
        std::fs::create_dir_all(&folder).unwrap();
        let outside = parent.join("outside.mp3");
        let inside = folder.join("actual file.mp3");
        std::fs::write(&outside, b"fixture").unwrap();
        std::fs::write(&inside, b"fixture").unwrap();

        let outputs = [folder.join("missing.srt"), outside, inside.clone()];
        assert_eq!(
            existing_download_output(&folder, &outputs),
            Some(inside.canonicalize().unwrap())
        );
        assert!(existing_download_output(&folder, &outputs[..2]).is_none());
        std::fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn sparse_channel_refresh_keeps_selected_rows_below_the_nominal_page_size() {
        let first = video("abcdefghijk", "First");
        let older = video("pqrstuvwxyz", "Older selection");
        let cached = vec![(first.clone(), false), (older.clone(), true)];
        let mut refreshed = reconcile_videos(&cached, vec![first], true);

        retain_cached_channel_videos(&mut refreshed, cached);

        assert_eq!(refreshed.len(), 2);
        assert_eq!(refreshed[1].0.id, older.id);
        assert!(refreshed[1].1);
    }

    #[test]
    fn scrolling_pagination_advances_in_batches_and_stops_at_end() {
        let mut pages = ChannelPages::default();
        pages.restore(None, 200);
        assert_eq!(pages.next_start, 201);
        assert!(pages.available);
        pages.fetching = true;
        pages.after_page(201, true);
        assert_eq!(pages.next_start, 401);
        assert!(pages.available);
        assert!(!pages.fetching);
        pages.restore(Some(401), 193);
        assert_eq!(pages.next_start, 401);
        assert!(pages.available);
        pages.after_page(401, false);
        assert!(!pages.available);
        pages.restore(Some(0), 458);
        assert!(!pages.available);
        pages.restore(None, 1_000);
        assert!(!pages.available);
        pages.restore(None, 398);
        assert_eq!(pages.next_start, 401);
    }

    #[test]
    fn next_page_preserves_old_selections_and_skips_duplicate_ids() {
        let mut rows = vec![(video("abcdefghijk", "Selected"), true)];
        let appended = append_channel_page(
            &mut rows,
            vec![
                video("abcdefghijk", "Duplicate"),
                video("pqrstuvwxyz", "New entry"),
                video("pqrstuvwxyz", "Repeated"),
            ],
        );
        assert_eq!(appended, 1);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0.title, "Selected");
        assert!(rows[0].1);
        assert!(!rows[1].1);
    }
}
