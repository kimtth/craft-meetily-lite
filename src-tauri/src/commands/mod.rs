use crate::audio::{
    append_wav_chunk, build_capture_streams, create_incremental_wav, list_input_devices,
    list_output_devices, mix_sources, pcm16_base64, prepare_playback, stop_playback_session,
    CaptureBuffers,
};
use crate::azure_auth::{self, AzureCliAccessToken, AzureCliStatus};
use crate::video::{self, ScreenTarget};
use crate::{
    default_capture_mode, default_language, read_store, write_store, AppSettings, AppState,
    AudioChunkEvent, AudioInputDevice, AudioOutputDevice, Meeting, PlaybackSession,
    RecorderSession, RecordingRuntimeStatus, ScreenAudioLevelEvent, ScreenProcessingStatusEvent,
    ScreenRecorderSession, Store, TranscriptEvent, TranscriptSegment, VideoRecording,
};
use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use rodio::{Decoder, Source};
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{
    AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, PhysicalSize, WebviewUrl,
    WebviewWindowBuilder,
};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::mpsc;
use uuid::Uuid;

pub(crate) mod meetings;
pub(crate) mod screen;
pub(crate) mod transcription;

const TRANSCRIPT_SAMPLE_RATE: f64 = 16_000.0;
const AUDIO_DEVICE_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const AUDIO_THREAD_STOP_TIMEOUT: Duration = Duration::from_secs(5);
type ScreenAudioCaptureHandle = (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>);
// Per-request Azure Speech Fast Transcription limits. Larger or longer media is
// split locally into parts (with margin below the two-hour limit).
const FAST_TRANSCRIPTION_MAX_BYTES: u64 = 250 * 1024 * 1024;
const FAST_TRANSCRIPTION_MAX_DURATION: Duration = Duration::from_secs(2 * 60 * 60);
const FAST_TRANSCRIPTION_PART_SECONDS: u64 = 110 * 60;
const FAST_TRANSCRIPTION_PARALLEL_PARTS: usize = 3;

fn now_string() -> String {
    Utc::now().to_rfc3339()
}

fn format_timestamp(seconds: f64) -> String {
    let total = seconds.max(0.0).floor() as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

struct MeetingOptions {
    title: Option<String>,
    audio_device_id: Option<String>,
    audio_device_name: Option<String>,
    system_audio_device_id: Option<String>,
    system_audio_device_name: Option<String>,
    capture_mode: String,
    language: String,
    transcription_engine: String,
}

fn make_meeting(options: MeetingOptions) -> Meeting {
    let now = now_string();
    Meeting {
        id: format!("meeting-{}", Uuid::new_v4()),
        title: options.title.unwrap_or_else(|| {
            format!("Meeting {}", chrono::Local::now().format("%Y-%m-%d %H-%M"))
        }),
        created_at: now.clone(),
        updated_at: now,
        duration_seconds: 0.0,
        transcript: Vec::new(),
        has_audio: false,
        recording_path: None,
        audio_device_id: options.audio_device_id,
        audio_device_name: options.audio_device_name,
        system_audio_device_id: options.system_audio_device_id,
        system_audio_device_name: options.system_audio_device_name,
        capture_mode: options.capture_mode,
        language: options.language,
        transcription_engine: options.transcription_engine,
        audio_source_meeting_id: None,
    }
}

fn detach_audio(meeting: &mut Meeting) {
    meeting.has_audio = false;
    meeting.recording_path = None;
    meeting.audio_source_meeting_id = None;
}

/// Keeps transcripts when their audio file disappeared; the meeting becomes
/// transcript-only instead of being dropped.
fn detach_missing_audio(meetings: &mut [Meeting]) {
    for meeting in meetings {
        if meeting.recording_path.as_deref().is_some_and(|path| !Path::new(path).exists()) {
            detach_audio(meeting);
        }
    }
}

/// Removes a meeting and returns the audio files nobody else can play anymore.
/// A retranscription shares its source's audio: deleting it keeps the file,
/// while deleting the source also deletes the shared file and leaves the
/// retranscriptions as transcript-only meetings.
fn remove_meeting_with_owned_audio(meetings: &mut Vec<Meeting>, meeting_id: &str) -> (Vec<String>, Vec<PathBuf>) {
    let Some(index) = meetings.iter().position(|meeting| meeting.id == meeting_id) else {
        return (Vec::new(), Vec::new());
    };
    let removed = meetings.remove(index);
    let mut affected = vec![removed.id.clone()];
    let mut candidates = Vec::new();
    match removed.audio_source_meeting_id.as_deref() {
        Some(owner) if meetings.iter().any(|meeting| meeting.id == owner) => {}
        _ => {
            candidates.extend(removed.recording_path.clone());
            for meeting in meetings.iter_mut() {
                if meeting.audio_source_meeting_id.as_deref() == Some(removed.id.as_str()) {
                    candidates.extend(meeting.recording_path.clone());
                    affected.push(meeting.id.clone());
                    detach_audio(meeting);
                }
            }
        }
    }
    candidates.sort();
    candidates.dedup();
    // Never delete a file that an unrelated remaining meeting still plays.
    candidates.retain(|path| !meetings.iter().any(|meeting| meeting.recording_path.as_deref() == Some(path.as_str())));
    (affected, candidates.into_iter().map(PathBuf::from).collect())
}

/// WAV files in the recordings folder that no meeting or video references.
/// They are leftovers from failed captures and appends.
fn unreferenced_recording_wavs(recordings_dir: &Path, store: &Store) -> Vec<PathBuf> {
    let canonical = |path: &Path| fs::canonicalize(path).ok();
    let referenced: Vec<PathBuf> = store.meetings.iter()
        .filter_map(|meeting| meeting.recording_path.as_deref())
        .chain(store.videos.iter().flat_map(|video| [Some(video.video_path.as_str()), video.audio_path.as_deref()]).flatten())
        .filter_map(|path| canonical(Path::new(path)))
        .collect();
    let Ok(entries) = fs::read_dir(recordings_dir) else { return Vec::new() };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("wav")))
        .filter(|path| canonical(path).is_some_and(|path| !referenced.contains(&path)))
        .collect()
}

/// Startup only: runs before any command can start a capture or import.
pub(crate) fn remove_unreferenced_recording_wavs(state: &AppState) -> Result<()> {
    let store = state.store.lock().map_err(|_| anyhow!("Store lock poisoned"))?;
    for path in unreferenced_recording_wavs(&state.data_dir.join("recordings"), &store) {
        if let Err(error) = fs::remove_file(&path) {
            eprintln!("Could not delete unused recording WAV {}: {error}", path.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod audio_ownership_tests {
    use super::*;

    fn meeting(id: &str, path: Option<&str>, source: Option<&str>) -> Meeting {
        let mut meeting = make_meeting(MeetingOptions {
            title: Some(id.into()), audio_device_id: None, audio_device_name: None,
            system_audio_device_id: None, system_audio_device_name: None,
            capture_mode: "microphone".into(), language: "en".into(), transcription_engine: "azure".into(),
        });
        meeting.id = id.into();
        meeting.has_audio = path.is_some();
        meeting.recording_path = path.map(Into::into);
        meeting.audio_source_meeting_id = source.map(Into::into);
        meeting
    }

    #[test]
    fn retranscription_uses_recovered_audio_and_rejects_detached_audio() {
        let mut meetings = vec![meeting("a", Some("a.wav"), None)];
        meetings[0].recording_path = Some("a.mp3".into());
        assert_eq!(retranscription_path(&meetings, "a").unwrap(), "a.mp3");
        detach_audio(&mut meetings[0]);
        assert!(retranscription_path(&meetings, "a").is_err());
        assert!(retranscription_path(&meetings, "deleted").is_err());
    }

    #[test]
    fn deleting_a_retranscription_keeps_the_shared_source_audio() {
        let mut meetings = vec![meeting("a", Some("a.mp3"), None), meeting("b", Some("a.mp3"), Some("a"))];
        let (affected, files) = remove_meeting_with_owned_audio(&mut meetings, "b");
        assert_eq!(affected, ["b"]);
        assert!(files.is_empty());
        assert!(meetings[0].has_audio);
    }

    #[test]
    fn deleting_the_source_deletes_shared_audio_and_keeps_retranscripts() {
        let mut meetings = vec![
            meeting("a", Some("merged.mp3"), None),
            meeting("b", Some("old.mp3"), Some("a")),
            meeting("c", Some("merged.mp3"), Some("a")),
            meeting("other", Some("other.mp3"), None),
        ];
        let (affected, files) = remove_meeting_with_owned_audio(&mut meetings, "a");
        assert_eq!(affected, ["a", "b", "c"]);
        assert_eq!(files, [PathBuf::from("merged.mp3"), PathBuf::from("old.mp3")]);
        assert_eq!(meetings.len(), 3);
        assert!(meetings[..2].iter().all(|m| !m.has_audio && m.recording_path.is_none() && m.audio_source_meeting_id.is_none()));
        assert!(meetings[2].has_audio);
    }

    #[test]
    fn orphaned_retranscription_deletes_its_unreferenced_audio() {
        let mut meetings = vec![meeting("b", Some("a.mp3"), Some("deleted"))];
        assert_eq!(remove_meeting_with_owned_audio(&mut meetings, "b").1, [PathBuf::from("a.mp3")]);
    }

    #[test]
    fn missing_audio_keeps_the_transcript_meeting() {
        let mut meetings = vec![meeting("a", Some("definitely-missing-synthetic.wav"), Some("x")), meeting("b", None, None)];
        detach_missing_audio(&mut meetings);
        assert_eq!(meetings.len(), 2);
        assert!(!meetings[0].has_audio && meetings[0].recording_path.is_none() && meetings[0].audio_source_meeting_id.is_none());
    }

    #[test]
    fn only_unreferenced_wavs_are_cleanup_candidates() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["linked.wav", "orphan.WAV", "kept.mp3", "video.mp4"] {
            fs::write(directory.path().join(name), b"x").unwrap();
        }
        let mut store = Store::default();
        store.meetings.push(meeting("a", Some(directory.path().join("linked.wav").to_str().unwrap()), None));
        assert_eq!(unreferenced_recording_wavs(directory.path(), &store), [directory.path().join("orphan.WAV")]);
    }
}

fn fast_transcription_file_details(path: &Path) -> Result<(String, u64, Duration), String> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| "Choose a WAV, MP3, or MP4 file.".to_string())?;
    if extension != "wav" && extension != "mp3" && extension != "mp4" {
        return Err("Fast transcription supports WAV, MP3, and MP4 files only.".to_string());
    }
    let metadata = fs::metadata(path).map_err(|error| error.to_string())?;
    if metadata.len() == 0 {
        return Err("The selected audio file is empty.".to_string());
    }
    // No size or length rejection: oversized media is split before upload.
    let duration = if extension == "mp4" {
        Duration::ZERO
    } else {
        let file = fs::File::open(path).map_err(|error| error.to_string())?;
        Decoder::new(BufReader::new(file))
            .map_err(|error| format!("Could not read the selected audio file: {error}"))?
            .total_duration()
            // MP3 decoders can return None for valid audio. As with MP4,
            // let Azure validate unknown durations and return the actual length;
            // do not decode the entire recording just to select/upload it.
            .unwrap_or(Duration::ZERO)
    };
    Ok((extension, metadata.len(), duration))
}

#[cfg(test)]
mod fast_transcription_file_tests {
    use super::*;

    #[test]
    fn wav_duration_and_invalid_audio_validation_are_preserved() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("audio.wav");
        let mut writer = hound::WavWriter::create(&path, hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        }).unwrap();
        for _ in 0..16_000 {
            writer.write_sample(0_i16).unwrap();
        }
        writer.finalize().unwrap();
        assert_eq!(fast_transcription_file_details(&path).unwrap().2, Duration::from_secs(1));

        let mp3 = folder.path().join("invalid.mp3");
        fs::write(&mp3, []).unwrap();
        assert!(fast_transcription_file_details(&mp3).unwrap_err().contains("empty"));
        fs::write(&mp3, b"not audio").unwrap();
        assert!(fast_transcription_file_details(&mp3).unwrap_err().contains("Could not read"));
    }

    #[test]
    #[ignore = "Read-only local MP3 regression; set MEETLY_TEST_MP3_PATH. No upload."]
    fn local_mp3_with_unknown_duration_is_accepted() {
        let path = PathBuf::from(std::env::var_os("MEETLY_TEST_MP3_PATH").expect("Set MEETLY_TEST_MP3_PATH"));
        let decoder = Decoder::new(BufReader::new(fs::File::open(&path).unwrap())).unwrap();
        assert_eq!(decoder.total_duration(), None, "Use an MP3 with unknown decoder duration");
        let (extension, bytes, duration) = fast_transcription_file_details(&path).unwrap();
        assert_eq!(extension, "mp3");
        assert!(bytes > 0);
        assert_eq!(duration, Duration::ZERO);
    }
}

pub(crate) fn fast_transcription_endpoint(endpoint: &str) -> Result<reqwest::Url, String> {
    const AZURE_COGNITIVE_SERVICES_SUFFIX: &str = ".cognitiveservices.azure.com";

    let mut endpoint = reqwest::Url::parse(endpoint.trim()).map_err(|_| {
        "Use the Azure Speech custom domain endpoint, for example https://your-resource.cognitiveservices.azure.com/.".to_string()
    })?;
    let host = endpoint.host_str().unwrap_or_default();
    let resource_name =
        host.strip_suffix(AZURE_COGNITIVE_SERVICES_SUFFIX)
            .filter(|resource_name| {
                !resource_name.is_empty()
                    && resource_name
                        .chars()
                        .all(|character| character.is_ascii_alphanumeric() || character == '-')
            });
    if endpoint.scheme() != "https"
        || resource_name.is_none()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.port().is_some_and(|port| port != 443)
        || endpoint.path() != "/"
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err("Use the Azure Speech custom domain endpoint, for example https://your-resource.cognitiveservices.azure.com/.".to_string());
    }
    endpoint.set_path("/speechtotext/transcriptions:transcribe");
    endpoint.set_query(Some("api-version=2025-10-15"));
    Ok(endpoint)
}

struct TemporaryMediaFile(Option<PathBuf>);

impl TemporaryMediaFile {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for TemporaryMediaFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.as_ref() {
            let _ = fs::remove_file(path);
        }
    }
}

fn safe_file_stem(value: &str) -> String {
    let sanitized: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    sanitized.trim_matches('-').to_lowercase()
}

fn find_meeting(store: &Store, meeting_id: &str) -> Result<Meeting> {
    store
        .meetings
        .iter()
        .find(|item| item.id == meeting_id)
        .cloned()
        .ok_or_else(|| anyhow!("Meeting not found"))
}

fn open_path_in_explorer(path: &Path) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(path)
            .spawn()
            .context("Failed to open File Explorer")?;
    }
    Ok(())
}

#[cfg(test)]
mod language_tests {
    use super::*;

    #[test]
    fn locale_normalization_roundtrips_canonical_azure_values() {
        for (input, expected) in [
            (" en-us ", "en-US"), ("KO_kr", "ko-KR"), ("ja-jp", "ja-JP"),
            ("ZH-cn", "zh-CN"), ("es-es", "es-ES"), ("fr-fr", "fr-FR"),
            ("DE-de", "de-DE"), ("en-gb", "en-GB"), ("sr-latn-rs", "sr-Latn-RS"),
        ] {
            assert_eq!(normalize_language(Some(input.into())), expected);
            assert_eq!(normalize_language(Some(expected.into())), expected);
        }
    }

    #[test]
    fn azure_bare_languages_use_supported_ui_locale_defaults() {
        for (input, expected) in [
            ("en", "en-US"), ("ko", "ko-KR"), ("ja", "ja-JP"), ("zh", "zh-CN"),
            ("es", "es-ES"), ("fr", "fr-FR"), ("de", "de-DE"), ("auto", "en-US"),
        ] {
            assert_eq!(normalize_azure_language(Some(input.into())), expected);
        }
        assert_eq!(normalize_language(Some("auto".into())), "auto");
        assert_eq!(normalize_language(Some("KO".into())), "ko");
        assert_eq!(normalize_language(Some("  ".into())), default_language());
        assert_eq!(normalize_language(None), default_language());
    }
}

fn select_path_in_explorer(path: &Path) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.to_string_lossy()))
            .spawn()
            .context("Failed to open File Explorer")?;
    }
    Ok(())
}

fn normalize_language(language: Option<String>) -> String {
    let value = language.unwrap_or_else(default_language);
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return default_language();
    }
    trimmed.replace('_', "-").split('-').enumerate().map(|(index, part)| {
        if index == 0 {
            part.to_ascii_lowercase()
        } else if part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_alphabetic()) {
            part.to_ascii_uppercase()
        } else if part.len() == 4 && part.bytes().all(|byte| byte.is_ascii_alphabetic()) {
            let mut script = part.to_ascii_lowercase();
            script[..1].make_ascii_uppercase();
            script
        } else {
            part.to_ascii_lowercase()
        }
    }).collect::<Vec<_>>().join("-")
}

fn normalized_meeting(mut meeting: Meeting) -> Meeting {
    meeting.language = if meeting.transcription_engine.starts_with("azure") {
        normalize_azure_language(Some(meeting.language))
    } else {
        normalize_language(Some(meeting.language))
    };
    meeting
}

fn normalize_azure_language(language: Option<String>) -> String {
    let language = normalize_language(language);
    match language.as_str() {
        "auto" | "en" => "en-US".into(),
        "ko" => "ko-KR".into(),
        "ja" => "ja-JP".into(),
        "zh" => "zh-CN".into(),
        "es" => "es-ES".into(),
        "fr" => "fr-FR".into(),
        "de" => "de-DE".into(),
        _ => language,
    }
}

fn normalized_settings(mut settings: AppSettings) -> AppSettings {
    for language in [&mut settings.language, &mut settings.foundry_local_language] {
        // Blank settings are intentionally left blank for frontend defaults.
        if !language.trim().is_empty() {
            *language = normalize_language(Some(language.clone()));
        }
    }
    if !settings.azure_language.trim().is_empty() {
        settings.azure_language = normalize_azure_language(Some(settings.azure_language));
    }
    settings
}

fn normalize_capture_mode(capture_mode: Option<String>) -> String {
    match capture_mode.unwrap_or_else(default_capture_mode).as_str() {
        "microphone" => "microphone".to_string(),
        "system" => "system".to_string(),
        _ => default_capture_mode(),
    }
}

pub(crate) fn append_segment_to_store(
    app: &AppHandle,
    meeting_id: &str,
    segment: TranscriptSegment,
) -> Result<()> {
    let state = app.state::<AppState>();
    let mut store = state
        .store
        .lock()
        .map_err(|_| anyhow!("Store lock poisoned"))?;
    if let Some(meeting) = store.meetings.iter_mut().find(|item| item.id == meeting_id) {
        meeting.transcript.push(segment);
        meeting.updated_at = now_string();
    }
    write_store(&state.data_dir, &store)
}

fn retranscription_path<'a>(meetings: &'a [Meeting], id: &str) -> Result<&'a str, String> {
    let meeting = meetings.iter().find(|item| item.id == id)
        .ok_or_else(|| "The meeting to retranscribe no longer exists.".to_string())?;
    meeting.recording_path.as_deref().filter(|_| meeting.has_audio)
        .ok_or_else(|| "This meeting no longer has saved audio.".to_string())
}

#[tauri::command]
pub(crate) fn get_retranscription_path(
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<String, String> {
    let _guard = state.recording_lifecycle_lock.try_lock().map_err(|error| match error {
        std::sync::TryLockError::WouldBlock =>
            "Recording recovery or another recording operation is in progress. Try Retranscribe again shortly.",
        std::sync::TryLockError::Poisoned(_) => "Recording lifecycle lock poisoned",
    })?;
    let store = state.store.lock().map_err(|_| "Store lock poisoned".to_string())?;
    let path = retranscription_path(&store.meetings, &meeting_id)?;
    if !std::path::Path::new(path).is_file() {
        return Err("The saved audio file could not be found.".to_string());
    }
    Ok(path.to_string())
}

#[tauri::command]
pub(crate) fn get_meetings(state: tauri::State<'_, AppState>) -> Result<Vec<Meeting>, String> {
    let store = state
        .store
        .lock()
        .map_err(|_| "Store lock poisoned".to_string())?;
    Ok(store.meetings.iter().cloned().map(normalized_meeting).collect())
}

#[tauri::command]
pub(crate) fn refresh_meetings(state: tauri::State<'_, AppState>) -> Result<Vec<Meeting>, String> {
    let refreshed = read_store(&state.data_dir).map_err(|error| error.to_string())?;
    let mut meetings: Vec<Meeting> = refreshed
        .meetings
        .into_iter()
        .map(normalized_meeting)
        .collect();
    detach_missing_audio(&mut meetings);
    let mut store = state
        .store
        .lock()
        .map_err(|_| "Store lock poisoned".to_string())?;
    store.meetings = meetings.clone();
    write_store(&state.data_dir, &store).map_err(|error| error.to_string())?;
    Ok(meetings)
}

#[tauri::command]
pub(crate) fn get_settings(state: tauri::State<'_, AppState>) -> Result<AppSettings, String> {
    let store = state
        .store
        .lock()
        .map_err(|_| "Store lock poisoned".to_string())?;
    Ok(normalized_settings(store.settings.clone()))
}

#[tauri::command]
pub(crate) fn save_settings(
    state: tauri::State<'_, AppState>,
    settings: AppSettings,
) -> Result<(), String> {
    let mut store = state
        .store
        .lock()
        .map_err(|_| "Store lock poisoned".to_string())?;
    let previous = std::mem::replace(&mut store.settings, normalized_settings(settings));
    if let Err(error) = write_store(&state.data_dir, &store) {
        store.settings = previous;
        return Err(error.to_string());
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn delete_meeting(
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<(), String> {
    // Keep the assistant lock through deletion: in-flight inference cannot
    // recreate private content after the meeting is removed.
    let _assistant_guard = crate::copilot::remove_for_meeting(&state.data_dir, &meeting_id)?;
    let (affected, owned_audio) = {
        let mut store = state
            .store
            .lock()
            .map_err(|_| "Store lock poisoned".to_string())?;
        remove_meeting_with_owned_audio(&mut store.meetings, &meeting_id)
    };
    {
        let mut playback = state
            .playback
            .lock()
            .map_err(|_| "Playback lock poisoned".to_string())?;
        // Release the file before deleting it; a retranscription playing the
        // shared audio loses it too.
        if playback
            .as_ref()
            .map(|session| affected.contains(&session.meeting_id))
            .unwrap_or(false)
        {
            if let Some(session) = playback.take() {
                stop_playback_session(session);
            }
        }
    }
    state.save_store().map_err(|error| error.to_string())?;
    for path in owned_audio {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn export_transcript(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<Option<String>, String> {
    let store = state
        .store
        .lock()
        .map_err(|_| "Store lock poisoned".to_string())?;
    let meeting = find_meeting(&store, &meeting_id).map_err(|error| error.to_string())?;
    let mut text = format!(
        "Meeting: {}\nCreated: {}\nDuration: {}\n\n",
        meeting.title,
        meeting.created_at,
        format_timestamp(meeting.duration_seconds)
    );
    for segment in &meeting.transcript {
        let speaker = segment.speaker_name.clone()
            .or_else(|| segment.speaker_id.as_ref().map(|id| format!("Speaker {id}")))
            .map(|name| format!("{name}: ")).unwrap_or_default();
        text.push_str(&format!(
            "[{}] {}{}\n",
            format_timestamp(segment.offset_seconds),
            speaker,
            segment.text
        ));
    }
    drop(store);

    let default_name = format!("{}-transcript.txt", safe_file_stem(&meeting.title));
    let Some(path) = app
        .dialog()
        .file()
        .add_filter("Transcript text", &["txt"])
        .set_file_name(&default_name)
        .blocking_save_file()
    else {
        return Ok(None);
    };

    let path = PathBuf::from(path.to_string());
    fs::write(&path, text).map_err(|error| error.to_string())?;
    Ok(Some(path.to_string_lossy().to_string()))
}

#[tauri::command]
pub(crate) fn export_assistant_chat(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    meeting_id: String,
    markdown: String,
) -> Result<Option<String>, String> {
    if markdown.trim().is_empty() || markdown.len() > 4_000_000 {
        return Err("Chat export is empty or exceeds the 4 MB export limit.".to_string());
    }
    let meeting = {
        let store = state.store.lock().map_err(|_| "Store lock poisoned".to_string())?;
        find_meeting(&store, &meeting_id).map_err(|error| error.to_string())?
    };
    let stem = safe_file_stem(&meeting.title);
    let default_name = format!("{}-assistant-chat.md", if stem.is_empty() { "meeting" } else { &stem });
    let Some(path) = app
        .dialog()
        .file()
        .add_filter("Markdown", &["md"])
        .set_file_name(&default_name)
        .blocking_save_file()
    else {
        return Ok(None);
    };
    let path = PathBuf::from(path.to_string());
    fs::write(&path, markdown)
        .map_err(|error| format!("Could not export assistant chat: {error}"))?;
    Ok(Some(path.to_string_lossy().to_string()))
}

#[tauri::command]
pub(crate) fn export_audio(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<Option<String>, String> {
    let store = state
        .store
        .lock()
        .map_err(|_| "Store lock poisoned".to_string())?;
    let meeting = find_meeting(&store, &meeting_id).map_err(|error| error.to_string())?;
    let source = meeting
        .recording_path
        .clone()
        .ok_or_else(|| "Recording not found".to_string())?;
    drop(store);

    let extension = Path::new(&source)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "wav".to_string());
    let (filter_name, filter_extensions): (&str, &[&str]) = match extension.as_str() {
        "mp3" => ("MP3 audio", &["mp3"]),
        _ => ("WAV audio", &["wav"]),
    };
    let default_name = format!("{}-recording.{extension}", safe_file_stem(&meeting.title));
    let Some(path) = app
        .dialog()
        .file()
        .add_filter(filter_name, filter_extensions)
        .set_file_name(&default_name)
        .blocking_save_file()
    else {
        return Ok(None);
    };

    let path = PathBuf::from(path.to_string());
    fs::copy(&source, &path).map_err(|error| error.to_string())?;
    Ok(Some(path.to_string_lossy().to_string()))
}

#[tauri::command]
pub(crate) fn open_meeting_folder(
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<(), String> {
    let store = state
        .store
        .lock()
        .map_err(|_| "Store lock poisoned".to_string())?;
    let meeting = find_meeting(&store, &meeting_id).map_err(|error| error.to_string())?;
    let Some(recording_path) = meeting.recording_path else {
        return open_path_in_explorer(&state.data_dir).map_err(|error| error.to_string());
    };
    let path = PathBuf::from(recording_path);
    if path.exists() {
        select_path_in_explorer(&path).map_err(|error| error.to_string())
    } else if let Some(parent) = path.parent() {
        open_path_in_explorer(parent).map_err(|error| error.to_string())
    } else {
        open_path_in_explorer(&state.data_dir).map_err(|error| error.to_string())
    }
}

#[tauri::command]
pub(crate) fn play_recording(
    state: tauri::State<'_, AppState>,
    meeting_id: String,
    offset_seconds: Option<f64>,
) -> Result<(), String> {
    let recording_path = {
        let store = state
            .store
            .lock()
            .map_err(|_| "Store lock poisoned".to_string())?;
        let meeting = find_meeting(&store, &meeting_id).map_err(|error| error.to_string())?;
        meeting
            .recording_path
            .ok_or_else(|| "Recording not found".to_string())?
    };

    // rodio's `OutputStream` is `!Send`, so a dedicated thread owns it. The
    // `Sink` is `Send + Sync` and is handed back to control playback from the
    // pause/resume/stop commands without any `unsafe impl Send`.
    let (setup_tx, setup_rx) = std::sync::mpsc::channel::<Result<rodio::Sink, String>>();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let thread =
        std::thread::spawn(
            move || match prepare_playback(&recording_path, offset_seconds) {
                Ok((sink, stream)) => {
                    if setup_tx.send(Ok(sink)).is_err() {
                        return;
                    }
                    let _ = stop_rx.recv();
                    drop(stream);
                }
                Err(error) => {
                    let _ = setup_tx.send(Err(error));
                }
            },
        );

    let sink = match setup_rx.recv() {
        Ok(Ok(sink)) => sink,
        Ok(Err(error)) => return Err(error),
        Err(_) => return Err("Playback thread stopped unexpectedly".to_string()),
    };

    let mut playback = state
        .playback
        .lock()
        .map_err(|_| "Playback lock poisoned".to_string())?;
    if let Some(existing) = playback.take() {
        stop_playback_session(existing);
    }
    *playback = Some(PlaybackSession {
        meeting_id,
        sink,
        stop_tx,
        thread,
    });
    Ok(())
}

#[tauri::command]
pub(crate) fn pause_playback(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let playback = state
        .playback
        .lock()
        .map_err(|_| "Playback lock poisoned".to_string())?;
    let Some(playback) = playback.as_ref() else {
        return Err("No active playback".to_string());
    };
    playback.sink.pause();
    Ok(())
}

#[tauri::command]
pub(crate) fn resume_playback(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let playback = state
        .playback
        .lock()
        .map_err(|_| "Playback lock poisoned".to_string())?;
    let Some(playback) = playback.as_ref() else {
        return Err("No active playback".to_string());
    };
    playback.sink.play();
    Ok(())
}

#[tauri::command]
pub(crate) fn set_mini_mode(app: AppHandle, enabled: bool) -> Result<(), String> {
    let Some(window) = app.get_webview_window("main") else {
        return Err("Main window not found".to_string());
    };
    // Relax the minimum size before shrinking so mini mode can actually get
    // small; restore the configured minimum (matching tauri.conf.json) on exit
    // so the full layout, including the recording list, has room again.
    let (min_size, size) = if enabled {
        (
            LogicalSize::new(320.0, 180.0),
            LogicalSize::new(360.0, 200.0),
        )
    } else {
        (
            LogicalSize::new(960.0, 560.0),
            LogicalSize::new(1040.0, 760.0),
        )
    };
    window
        .set_min_size(Some(min_size))
        .map_err(|error| error.to_string())?;
    window.set_size(size).map_err(|error| error.to_string())?;
    window
        .set_always_on_top(enabled)
        .map_err(|error| error.to_string())?;
    Ok(())
}
