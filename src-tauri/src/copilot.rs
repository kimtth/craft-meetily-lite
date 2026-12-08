//! Meeting assistant IPC. This module never writes the application's Store.
//! SDK/runtime/auth packaging validation remains assumption A7; no inference
//! runs except an explicit, consented ask_copilot invocation.
mod schema;
mod runtime;
mod storage;

pub(crate) use schema::{AssistantState, CopilotStatus};
use crate::{AppState, Meeting};
use schema::{Evidence, ModelReply, Snapshot};
use serde_json::json;
use std::{collections::BTreeSet, future::Future, sync::OnceLock, time::Duration};
use tauri::{AppHandle, State};
use tokio::sync::Semaphore;

// Bound paid work across meetings as well as within one meeting.
static RUNTIME_SLOTS: OnceLock<Semaphore> = OnceLock::new();
const MAX_PARALLEL_CHUNKS: usize = 4;

// At most one extra paid turn per stage (each chunk, and the final answer).
// Retry only validation failures using the original evidence and safe validator
// feedback; never feed rejected output back as instructions or persist it.
async fn generate_validated<T, F, Fut, V>(
    mut input: serde_json::Value,
    stage: &str,
    mut generate: F,
    validate: V,
) -> Result<T, String>
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: Future<Output = Result<String, String>>,
    V: Fn(&str) -> Result<T, String>,
{
    let mut retry_used = false;
    loop {
        let raw = generate(input.clone()).await.map_err(|error| format!("{stage}: {error}"))?;
        match validate(&raw) {
            Ok(value) => return Ok(value),
            Err(error) if !retry_used => {
                retry_used = true;
                input["validationFeedback"] = json!({
                    "error": error,
                    "instruction": "Regenerate from the supplied evidence. Use only exact allowedSourceIds supporting each claim. Do not invent missing evidence. Follow the required JSON shape. If a length limit was exceeded, substantially shorten the named field and use fewer concise points. UTF-8 bytes are not characters: Japanese/Korean/Chinese usually take 3 bytes per character, emoji up to 4. Return a complete shorter JSON object, never a truncated one."
                });
            }
            Err(error) => return Err(format!("{stage}: {error}. The validation retry for this step has been used; existing saved results are unchanged.")),
        }
    }
}

pub(crate) fn remove_for_meeting(root: &std::path::Path, id: &str) -> Result<std::fs::File, String> {
    let guard = storage::lock(root, id)?;
    storage::remove(root, id)?;
    Ok(guard)
}

fn meeting(state: &AppState, id: &str) -> Result<Meeting, String> {
    state.store.lock().map_err(|_| "Meeting store unavailable".to_string())?
        .meetings.iter().find(|m| m.id == id).cloned()
        .ok_or_else(|| "Meeting not found".to_string())
}

fn validate_current(current: &Meeting, snapshot: &Snapshot) -> Result<(), String> {
    if !snapshot.is_safe_for(current)? {
        return Err("Snapshot evidence or meeting metadata changed during the request; result discarded without replacing assistant state. Ask again using the current transcript.".into());
    }
    Ok(())
}

fn check_current(state: &AppState, id: &str, snapshot: &Snapshot) -> Result<(), String> {
    validate_current(&meeting(state, id)?, snapshot)
}

// Caller holds the Store mutex across this check and atomic file replacement.
fn commit_snapshot(root: &std::path::Path, latest: &Meeting, snapshot: &Snapshot, saved: &storage::Saved) -> Result<(), String> {
    validate_current(latest, snapshot)?;
    storage::save(root, &latest.id, saved)
}

fn history_input(saved: &storage::Saved, current: &Meeting) -> Result<serde_json::Value, String> {
    // Strip structured citation IDs, local inline markers and coverage; do not
    // send recap/action objects as evidence. Legacy text is context only and
    // cannot extend the model's request-local citation allowlist. No disk edits.
    let history: Vec<_> = saved.history_for(current)?.into_iter()
        .map(|message| {
            let text = if message.role == schema::Role::Assistant { schema::history_text(&message.text) } else { message.text };
            json!({"role":message.role, "text":text})
        }).collect();
    let history_json = serde_json::to_string(&history).map_err(|_| "Could not encode history")?;
    if history_json.len() > schema::MAX_HISTORY_BYTES || saved.assistant.messages.len() > 198 {
        return Err("Assistant history limit reached; no history was truncated or sent.".into());
    }
    Ok(json!(history))
}

#[tauri::command]
pub(crate) async fn get_meeting_assistant(
    meeting_id: String,
    state: State<'_, AppState>,
) -> Result<AssistantState, String> {
    meeting(&state, &meeting_id)?;
    let _lock = storage::lock(&state.data_dir, &meeting_id)?;
    let saved = storage::load(&state.data_dir, &meeting_id)?;
    let current = meeting(&state, &meeting_id)?;
    // Reading never writes assistant JSON or silently regenerates anything.
    // An append retains the saved response, fingerprint and historical coverage.
    saved.state_for(&current)
}

#[tauri::command]
pub(crate) async fn clear_meeting_assistant(
    meeting_id: String,
    state: State<'_, AppState>,
) -> Result<AssistantState, String> {
    meeting(&state, &meeting_id)?;
    // Local assistant file only. In-flight generation holds the same lock and
    // must finish before clearing; it cannot resurrect a cleared response.
    storage::clear(&state.data_dir, &meeting_id)
}

#[tauri::command]
pub(crate) async fn copilot_status(account: Option<String>) -> CopilotStatus {
    if let Err(detail) = schema::validate_account(account.as_deref()) {
        return CopilotStatus::unavailable(detail);
    }
    let Ok(_slot) = RUNTIME_SLOTS.get_or_init(|| Semaphore::new(2)).try_acquire() else {
        return CopilotStatus::unavailable("Copilot is busy; retry status shortly");
    };
    // Account enumeration is opt-in via this IPC only, never via Runtime::status
    // (which is also called during inference). Failure is an empty picker.
    let accounts = runtime::local_accounts().await;
    let mut result = match runtime::Runtime::start(account.as_deref()).await {
        Ok(runtime) => {
            let result = runtime.status().await;
            match runtime.close().await {
                Ok(()) => result,
                Err(detail) => CopilotStatus::unavailable(detail),
            }
        }
        Err(detail) => CopilotStatus::unavailable(detail),
    };
    result.accounts = accounts;
    result
}

#[tauri::command]
pub(crate) async fn ask_copilot(
    app: AppHandle,
    state: State<'_, AppState>,
    meeting_id: String,
    prompt: String,
    kind: String,
    model: Option<String>,
    consent: bool,
    account: Option<String>,
) -> Result<AssistantState, String> {
    // Must remain before runtime extraction/start, auth checks, or prompt construction.
    let kind = schema::validate_request(consent, &kind, &prompt, model.as_deref())?;
    schema::validate_account(account.as_deref())?;
    // Server-owned clone of confirmed Store segments at entry. Recording can
    // append freely afterward; no caller-supplied or provisional evidence.
    let current = meeting(&state, &meeting_id)?;
    let snapshot = Snapshot::capture(&current)?;
    let evidence = Evidence::from_meeting(&current)?;
    let (model_evidence, source_map) = evidence.for_model()?;
    let _lock = storage::lock(&state.data_dir, &meeting_id)?;
    let mut saved = storage::load(&state.data_dir, &meeting_id)?;
    let chunks = model_evidence.chunks()?; // Preflight every chunk before cloud work.
    // Safe append-only turns keep context; edits/legacy uncertainty omit it.
    // Neither case requires generating a recap before the next question.
    let history = history_input(&saved, &current)?;
    let _slot = RUNTIME_SLOTS.get_or_init(|| Semaphore::new(2)).try_acquire()
        .map_err(|_| "Copilot is busy with other meetings; retry shortly")?;
    let runtime = runtime::Runtime::start(account.as_deref()).await?;
    let work = async {
        let status = runtime.status().await;
        if !status.authenticated || status.models.is_empty() {
            return Err(status.detail);
        }
        let chosen = match model {
            Some(ref id) if status.models.iter().any(|m| &m.id == id) => id.clone(),
            Some(_) => return Err("Selected model is unavailable; refresh Copilot status".into()),
            None => status.models[0].id.clone(),
        };
        let mut notes = Vec::new();
        if chunks.len() > 1 {
            check_current(&state, &meeting_id, &snapshot)?;
            // Chunks are independent, so summarize them concurrently; the
            // result order matches chunk order.
            let parts = chunks.len();
            let chunk_slots = Semaphore::new(MAX_PARALLEL_CHUNKS);
            let mut pending = Vec::with_capacity(parts);
            for (index, chunk) in chunks.iter().enumerate() {
                let (runtime, chosen, prompt, slots) = (&runtime, &chosen, &prompt, &chunk_slots);
                pending.push(async move {
                    let _slot = slots.acquire().await.map_err(|error| error.to_string())?;
                    let permitted: BTreeSet<_> = chunk.iter().map(|part| part.id.clone()).collect();
                    let input = json!({"task":"chunk", "part":index + 1,
                        "parts":parts, "question":prompt, "transcript":chunk,
                        "allowedSourceIds":permitted,
                        "outputLimits":{"maxTextUtf8Bytes":schema::MAX_CHUNK_TEXT_BYTES,
                            "maxJsonUtf8Bytes":schema::MAX_CHUNK_OUTPUT_BYTES,
                            "targetTextCharacters":600}});
                    generate_validated(input, &format!("Transcript chunk {}/{}", index + 1, parts),
                        |input| runtime.generate(chosen, schema::CHUNK_INSTRUCTIONS, input),
                        |raw| schema::validate_chunk(raw, chunk)).await
                });
            }
            notes = futures_util::future::try_join_all(pending).await?;
        }
        check_current(&state, &meeting_id, &snapshot)?;
        let permitted: BTreeSet<String> = if notes.is_empty() {
            chunks[0].iter().map(|part| part.id.clone()).collect()
        } else {
            notes.iter().flat_map(|note| note.source_ids.iter().cloned()).collect()
        };
        let input = if notes.is_empty() {
            json!({"task":kind.as_str(), "question":prompt,
                "transcript":chunks[0], "history":history, "allowedSourceIds":permitted})
        } else {
            json!({"task":kind.as_str(), "question":prompt,
                "chunkNotes":notes, "history":history, "allowedSourceIds":permitted,
                "notice":"Every transcript chunk was summarized; summaries are lossy. Do not claim exhaustive detail."})
        };
        let reply = generate_validated(input, "Final meeting answer",
            |input| runtime.generate(&chosen, schema::REPLY_INSTRUCTIONS, input),
            |raw| {
                let mut reply = schema::validate_reply(raw, kind, &model_evidence)?;
                // Synthesis citations must also have survived summarization.
                schema::validate_reply_sources(&reply, &permitted)?;
                // Include inline conversion/budget failures in the same single
                // validation retry. UI/storage receive original IDs only.
                reply.restore_source_ids(&source_map)?;
                Ok(reply)
            }).await?;
        Ok::<ModelReply, String>(reply)
    };
    let result = tokio::time::timeout(Duration::from_secs(600), work).await
        .map_err(|_| "Copilot request exceeded the 10-minute budget; nothing was saved".to_string())
        .and_then(|r| r);
    let cleanup = runtime.close().await;
    let reply = result?;
    cleanup?;
    saved.apply_reply(&current, kind, prompt, reply)?;
    // No await while holding Store; check + atomic assistant commit cannot race
    // transcript append/deletion. Store is READ ONLY throughout this module.
    {
        let store = state.store.lock().map_err(|_| "Meeting store unavailable")?;
        let latest = store.meetings.iter().find(|m| m.id == meeting_id)
            .ok_or("Meeting was deleted; result discarded")?;
        commit_snapshot(&state.data_dir, latest, &snapshot, &saved)?;
    }
    // Deliberately no provisional copilot-delta events: only validated committed
    // content is returned. No background subscription/task can outlive the call.
    let _ = app;
    Ok(saved.assistant)
}

#[tauri::command]
pub(crate) async fn set_action_item_done(
    state: State<'_, AppState>,
    meeting_id: String,
    action_id: String,
    done: bool,
) -> Result<AssistantState, String> {
    meeting(&state, &meeting_id)?;
    let _lock = storage::lock(&state.data_dir, &meeting_id)?;
    let mut saved = storage::load(&state.data_dir, &meeting_id)?;
    let action = saved.assistant.action_items.iter_mut().find(|a| a.id == action_id)
        .ok_or("Action item not found in this meeting")?;
    action.done = done;
    saved.completions.insert(action.id.clone(), done);
    let store = state.store.lock().map_err(|_| "Meeting store unavailable")?;
    let current = store.meetings.iter().find(|m| m.id == meeting_id).ok_or("Meeting not found")?;
    storage::save(&state.data_dir, &meeting_id, &saved)?;
    saved.state_for(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use schema::Kind;
    use std::{cell::RefCell, collections::VecDeque, future::ready, rc::Rc};

    #[test]
    fn status_wire_has_explicit_null_identity_source_and_safe_account_array() {
        let unavailable = serde_json::to_value(CopilotStatus::unavailable("Synthetic failure")).unwrap();
        assert_eq!(unavailable, json!({"authenticated":false,"detail":"Synthetic failure","models":[],
            "login":null,"credentialSource":null,"accounts":[]}));
        let status = CopilotStatus { authenticated: true, detail: "Synthetic success".into(),
            models: vec![schema::CopilotModel { id: "auto".into(), name: "Auto".into() }],
            login: Some("synthetic_managed".into()), credential_source: Some("gh:github.com:synthetic_managed".into()),
            accounts: vec!["synthetic-active".into(), "synthetic_managed".into()] };
        assert_eq!(serde_json::to_value(status).unwrap(), json!({"authenticated":true,"detail":"Synthetic success",
            "models":[{"id":"auto","name":"Auto"}],"login":"synthetic_managed",
            "credentialSource":"gh:github.com:synthetic_managed","accounts":["synthetic-active","synthetic_managed"]}));
    }

    #[tokio::test]
    async fn invalid_status_account_is_rejected_without_processes_or_network() {
        let status = copilot_status(Some("--invalid-synthetic-account".into())).await;
        assert!(!status.authenticated);
        assert!(status.accounts.is_empty());
        assert!(status.models.is_empty());
        assert!(status.login.is_none());
        assert!(status.credential_source.is_none());
        assert!(!status.detail.contains("--invalid-synthetic-account"));
    }

    fn chunk() -> Vec<schema::EvidencePart> {
        vec![schema::EvidencePart { id: "e1".into(), offset_seconds: 42.0, text: "Synthetic fact".into() }]
    }

    #[test]
    fn new_inline_reply_roundtrips_and_history_projection_never_rewrites_legacy_messages() {
        let meeting = schema::synthetic_meeting();
        let root = tempfile::tempdir().unwrap();
        let _guard = storage::lock(root.path(), &meeting.id).unwrap();
        let mut saved = storage::load(root.path(), &meeting.id).unwrap();
        saved.apply_reply(&meeting, Kind::Chat, "Old question".into(),
            ModelReply::Chat { text: "Legacy 【e1、e10】".into(), source_ids: vec!["source-a".into()] }).unwrap();
        let legacy = serde_json::to_value(&saved.assistant.messages).unwrap();
        let (evidence, map) = Evidence::from_meeting(&meeting).unwrap().for_model().unwrap();
        let mut reply = schema::validate_reply(r#"{"kind":"chat","text":"New [e2]","sourceIds":["e2"]}"#, Kind::Chat, &evidence).unwrap();
        reply.restore_source_ids(&map).unwrap();
        saved.apply_reply(&meeting, Kind::Chat, "New question".into(), reply).unwrap();
        storage::save(root.path(), &meeting.id, &saved).unwrap();
        let saved = storage::load(root.path(), &meeting.id).unwrap();
        let before = serde_json::to_value(&saved).unwrap();
        assert_eq!(serde_json::to_value(&saved.assistant.messages[..2]).unwrap(), legacy);
        assert_eq!(saved.assistant.messages[3].text, "New [[cite:v1:1]]");
        assert_eq!(saved.assistant.messages[3].source_ids, ["source-b"]);
        let history = history_input(&saved, &meeting).unwrap();
        assert_eq!(history[1]["text"], "Legacy 【e1、e10】");
        assert_eq!(history[3]["text"], "New ");
        assert_eq!(serde_json::to_value(&saved).unwrap(), before);
    }

    #[tokio::test]
    async fn append_during_inference_commits_only_entry_evidence_and_keeps_followup_context() {
        let entry = schema::synthetic_meeting();
        let snapshot = Snapshot::capture(&entry).unwrap();
        let (evidence, aliases) = Evidence::from_meeting(&entry).unwrap().for_model().unwrap();
        let live = Rc::new(RefCell::new(entry.clone()));
        let root = tempfile::tempdir().unwrap();
        let _guard = storage::lock(root.path(), &entry.id).unwrap();
        let mut saved = storage::load(root.path(), &entry.id).unwrap();
        let input = json!({"transcript":evidence.parts, "allowedSourceIds":["e1", "e2"]});
        let inference = generate_validated(input, "Synthetic answer", |input| {
            let live = live.clone();
            let root = root.path();
            let id = &entry.id;
            async move {
                tokio::task::yield_now().await;
                assert_eq!(live.borrow().transcript.len(), 3);
                // The assistant file lock still excludes competing writers,
                // while the recording task has freely appended to the meeting.
                assert!(storage::lock(root, id).is_err());
                assert_eq!(input["transcript"].as_array().unwrap().len(), 2);
                assert_eq!(input["allowedSourceIds"], json!(["e1", "e2"]));
                Ok(r#"{"kind":"chat","text":"Synthetic answer","sourceIds":["e1"]}"#.into())
            }
        }, |raw| schema::validate_reply(raw, Kind::Chat, &evidence));
        let recording = async {
            let mut latest = live.borrow_mut();
            let mut appended = latest.transcript[1].clone();
            appended.id = "source-c".into();
            appended.offset_seconds = 40.0;
            appended.text = "A new fact after the question".into();
            latest.transcript.push(appended);
        };
        let (reply, ()) = tokio::join!(inference, recording);
        let mut reply = reply.unwrap();
        reply.restore_source_ids(&aliases).unwrap();
        saved.apply_reply(&entry, Kind::Chat, "Question at entry".into(), reply).unwrap();
        commit_snapshot(root.path(), &live.borrow(), &snapshot, &saved).unwrap();
        let saved = storage::load(root.path(), &entry.id).unwrap();
        let current = live.borrow();
        let state = saved.state_for(&current).unwrap();
        assert_eq!(state.context_segment_count, Some(2));
        assert_eq!(state.context_through_seconds, Some(20.0));
        assert_eq!(state.transcript_fingerprint.as_deref(), Some(snapshot.transcript_fingerprint.as_str()));
        assert_eq!(state.messages[1].source_ids, ["source-a"]);
        // Post-entry speech is neither citation evidence nor an alias in this
        // turn. The next question gets it, alongside context-only old answers.
        assert!(schema::validate_reply(r#"{"kind":"chat","text":"New fact","sourceIds":["e3"]}"#,
            Kind::Chat, &evidence).is_err());
        let history = history_input(&saved, &current).unwrap();
        assert_eq!(history, json!([
            {"role":"user", "text":"Question at entry"},
            {"role":"assistant", "text":"Synthetic answer"}
        ]));
        assert!(!history.to_string().contains("source-a"));
        let (followup, next_aliases) = Evidence::from_meeting(&current).unwrap().for_model().unwrap();
        assert_eq!(followup.parts.len(), 3);
        assert_eq!(next_aliases["e3"], "source-c");
        assert!(schema::validate_reply(r#"{"kind":"chat","text":"New fact","sourceIds":["e3"]}"#,
            Kind::Chat, &followup).is_ok());
    }

    #[tokio::test]
    async fn evidence_mutations_during_inference_fail_commit_without_replacing_saved_state() {
        for mutation in ["edit", "delete", "reorder", "speaker", "metadata"] {
            let entry = schema::synthetic_meeting();
            let snapshot = Snapshot::capture(&entry).unwrap();
            let (evidence, aliases) = Evidence::from_meeting(&entry).unwrap().for_model().unwrap();
            let live = Rc::new(RefCell::new(entry.clone()));
            let root = tempfile::tempdir().unwrap();
            let _guard = storage::lock(root.path(), &entry.id).unwrap();
            let mut saved = storage::load(root.path(), &entry.id).unwrap();
            saved.apply_reply(&entry, Kind::Chat, "Previous question".into(),
                ModelReply::Chat { text: "Previously saved answer".into(), source_ids: vec!["source-a".into()] }).unwrap();
            storage::save(root.path(), &entry.id, &saved).unwrap();
            let before = serde_json::to_vec(&saved).unwrap();
            let inference = async {
                tokio::task::yield_now().await;
                // Valid original citations cannot bypass the final snapshot
                // check when their underlying evidence changed during await.
                schema::validate_reply(r#"{"kind":"chat","text":"New answer","sourceIds":["e1"]}"#,
                    Kind::Chat, &evidence).unwrap()
            };
            let recording = async {
                let mut changed = live.borrow_mut();
                match mutation {
                    "edit" => changed.transcript[0].text.push_str(" changed"),
                    "delete" => { changed.transcript.remove(0); }
                    "reorder" => changed.transcript.swap(0, 1),
                    "speaker" => changed.transcript[0].speaker_name = Some("Someone else".into()),
                    "metadata" => changed.title.push_str(" changed"),
                    _ => unreachable!(),
                }
            };
            let (mut reply, ()) = tokio::join!(inference, recording);
            reply.restore_source_ids(&aliases).unwrap();
            saved.apply_reply(&entry, Kind::Chat, "New question".into(), reply).unwrap();
            assert!(validate_current(&live.borrow(), &snapshot).is_err(), "{mutation}");
            assert!(commit_snapshot(root.path(), &live.borrow(), &snapshot, &saved).is_err(), "{mutation}");
            let reloaded = storage::load(root.path(), &entry.id).unwrap();
            assert_eq!(serde_json::to_vec(&reloaded).unwrap(), before, "{mutation}");
            assert_eq!(history_input(&reloaded, &live.borrow()).unwrap(), json!([]));
        }
    }

    #[tokio::test]
    async fn invalid_citation_retries_once_with_safe_feedback_and_same_evidence() {
        let inputs = RefCell::new(Vec::new());
        let mut outputs = VecDeque::from([
            r#"{"text":"PRIVATE MODEL OUTPUT","sourceIds":["foreign-secret"]}"#,
            r#"{"text":"Synthetic fact","sourceIds":["e1","e1"]}"#,
        ]);
        let input = json!({"transcript":chunk(), "allowedSourceIds":["e1"]});
        let note = generate_validated(input.clone(), "Transcript chunk 1/2",
            |input| { inputs.borrow_mut().push(input); ready(Ok(outputs.pop_front().unwrap().to_string())) },
            |raw| schema::validate_chunk(raw, &chunk())).await.unwrap();
        assert_eq!(note.source_ids, ["e1"]);
        let inputs = inputs.borrow();
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[1]["transcript"], input["transcript"]);
        assert_eq!(inputs[1]["allowedSourceIds"], input["allowedSourceIds"]);
        let feedback = inputs[1]["validationFeedback"].to_string();
        assert!(feedback.contains("chunk.sourceIds"));
        assert!(!feedback.contains("foreign-secret"));
        assert!(!feedback.contains("PRIVATE MODEL OUTPUT"));
    }

    #[tokio::test]
    async fn oversized_multilingual_note_retry_gets_exact_limits_without_rejected_content() {
        let inputs = RefCell::new(Vec::new());
        let short = "あ".repeat(1_500);
        let mut outputs = VecDeque::from([
            json!({"text":"秘".repeat(2_001), "sourceIds":["e1"]}).to_string(),
            json!({"text":short, "sourceIds":["e1"]}).to_string(),
        ]);
        let input = json!({"transcript":chunk(), "allowedSourceIds":["e1"]});
        let note = generate_validated(input.clone(), "Transcript chunk 1/2",
            |value| { inputs.borrow_mut().push(value); ready(Ok(outputs.pop_front().unwrap())) },
            |raw| schema::validate_chunk(raw, &chunk())).await.unwrap();
        assert_eq!(note.text, short);
        let inputs = inputs.borrow();
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[1]["transcript"], input["transcript"]);
        let feedback = inputs[1]["validationFeedback"].to_string();
        for expected in ["chunk.text", "6003", "6000", "substantially shorten", "UTF-8"] {
            assert!(feedback.contains(expected), "{expected}");
        }
        assert!(!feedback.contains('秘'));
    }

    #[tokio::test]
    async fn each_stage_gets_exactly_one_validation_retry() {
        let mut calls = 0;
        let result = generate_validated(json!({}), "Transcript chunk 2/3",
            |_| { calls += 1; ready(Ok(r#"{"text":"Invalid","sourceIds":[]}"#.to_string())) },
            |raw| schema::validate_chunk(raw, &chunk())).await;
        assert_eq!(calls, 2);
        let error = result.unwrap_err();
        assert!(error.contains("Transcript chunk 2/3"));
        assert!(error.contains("missing"));
        assert!(error.contains("existing saved results are unchanged"));
        // A failed chunk retry does not consume the final answer's retry.
        let mut final_calls = 0;
        let result = generate_validated(json!({}), "Final meeting answer",
            |_| { final_calls += 1; ready(Ok("not JSON".to_string())) },
            |raw| schema::validate_chunk(raw, &chunk())).await;
        assert!(result.is_err());
        assert_eq!(final_calls, 2);
    }

    #[tokio::test]
    async fn successful_validation_never_spends_retry_budget() {
        let mut calls = 0;
        generate_validated(json!({}), "Chunk",
            |_| { calls += 1; ready(Ok(r#"{"text":"Synthetic","sourceIds":["e1"]}"#.into())) },
            |raw| schema::validate_chunk(raw, &chunk())).await.unwrap();
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn transport_errors_do_not_trigger_paid_validation_retries() {
        let mut calls = 0;
        let error = generate_validated(json!({}), "Final meeting answer",
            |_| { calls += 1; ready(Err("Service unavailable".into())) },
            |raw| schema::validate_chunk(raw, &chunk())).await.unwrap_err();
        assert_eq!(calls, 1);
        assert!(error.contains("Final meeting answer: Service unavailable"));
    }
}