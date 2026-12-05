mod admin;
mod convert;
mod lyrics_gen;
mod thumbnail_client;

use anyhow::Result;
use axum::{
    body::Body,
    extract::Path,
    http::HeaderMap,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use convert::{convert_mp3_to_mp4, ConvertErrorResponse, ConvertResponse};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::Utc;
use clap::Parser;
use id3::frame::{Comment, Content, Frame, Lyrics as Id3Lyrics};
use id3::{Tag, TagLike, Version};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Seek},
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tower_http::{
    cors::{Any, CorsLayer},
};

/// Music Creator - Generate songs using ACEMusic AI
#[derive(Parser)]
#[command(name = "music-creator")]
#[command(about = "Generate songs using ACEMusic AI")]
struct CliArgs {
    /// ACEMusic API key (overrides ACESTEP_API_KEY environment variable)
    #[arg(long = "api-key")]
    api_key: Option<String>,

    /// Server port (overrides PORT environment variable)
    #[arg(long, default_value_t = 8001)]
    port: u16,

    /// Output directory for generated MP3 files (defaults to "output")
    #[arg(long, default_value = "output")]
    output_dir: String,

    /// Accepted songs directory (defaults to "accepted")
    #[arg(long, default_value = "accepted")]
    accepted_dir: String,

    /// Use local AceStep API instead of cloud API
    #[arg(long)]
    local_api: bool,

    /// Local API base URL (used when --local-api is set)
    #[arg(long, default_value = "http://localhost:8001")]
    local_api_url: String,
}

impl std::fmt::Debug for CliArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CliArgs")
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("port", &self.port)
            .field("output_dir", &self.output_dir)
            .field("accepted_dir", &self.accepted_dir)
            .field("local_api", &self.local_api)
            .field("local_api_url", &self.local_api_url)
            .finish()
    }
}

const BASE_URL: &str = "https://api.acemusic.ai";

/// Local AceStep API - Release Task request payload
#[derive(Debug, Serialize)]
struct LocalReleaseTaskRequest {
    prompt: String,
    lyrics: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default)]
    thinking: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    inference_steps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guidance_scale: Option<f32>,
    #[serde(default)]
    batch_size: u32,
}

/// Local AceStep API - Release Task response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct LocalReleaseTaskResponse {
    #[serde(default)]
    data: Option<LocalTaskData>,
    #[serde(default)]
    code: i32,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct LocalTaskData {
    #[serde(alias = "task_id")]
    id: Option<String>,
    #[serde(default)]
    status: Option<i32>,
}

/// Local AceStep API - Query Result request payload
#[derive(Debug, Serialize)]
struct LocalQueryResultRequest {
    task_id_list: Vec<String>,
}

/// Local AceStep API - Query Result response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct LocalQueryResultResponse {
    #[serde(default)]
    data: Option<LocalQueryResultData>,
    #[serde(default)]
    code: i32,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct LocalQueryResultData {
    result: Option<String>,
}

/// Parsed result from query_result
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct LocalTaskResult {
    #[serde(default)]
    status: i32,
    #[serde(default)]
    file: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    lyrics: String,
    #[serde(default)]
    metas: serde_json::Value,
}

/// Request payload from the frontend form
#[derive(Debug, Deserialize)]
struct GenerateRequest {
    song_name: String,
    artist: String,
    #[serde(default)]
    tags: Vec<String>,
    lyrics: String,
    prompt: String,
    #[serde(default = "default_duration")]
    duration: u32,
    #[serde(default = "default_bpm")]
    bpm: u32,
    #[serde(default = "default_local_model")]
    local_model: String,
    #[serde(default)]
    inference_steps: Option<u32>,
    #[serde(default)]
    guidance_scale: Option<f32>,
}

fn default_duration() -> u32 {
    180
}

fn default_bpm() -> u32 {
    120
}

fn default_local_model() -> String {
    "acestep-v15-turbo".to_string()
}

fn validate_local_generation_settings(req: &GenerateRequest) -> Result<(), String> {
    let max_steps = match req.local_model.as_str() {
        "acestep-v15-turbo" => 20,
        "acestep-v15-base" | "acestep-v15-sft" => 200,
        _ => return Err("Unsupported local ACE-Step model".to_string()),
    };

    if let Some(steps) = req.inference_steps {
        if !(1..=max_steps).contains(&steps) {
            return Err(format!(
                "Inference steps must be between 1 and {} for {}",
                max_steps, req.local_model
            ));
        }
    }

    if let Some(scale) = req.guidance_scale {
        if !scale.is_finite() || !(1.0..=15.0).contains(&scale) {
            return Err("Guidance scale must be between 1.0 and 15.0".to_string());
        }
    }

    Ok(())
}

pub(crate) fn normalize_tags(tags: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    tags.into_iter()
        .filter_map(|tag| {
            let tag = tag.trim().to_string();
            if tag.is_empty() || !seen.insert(tag.to_lowercase()) {
                None
            } else {
                Some(tag)
            }
        })
        .collect()
}


/// Error response
#[derive(Debug, Serialize)]
struct ErrorResponse {
    error: String,
}

/// Error response for thumbnail generation
#[derive(Debug, Serialize)]
struct ThumbnailErrorResponse {
    error: String,
}

/// Request for thumbnail generation with optional user prompt
#[derive(Debug, Deserialize)]
struct ThumbnailRequest {
    #[serde(default)]
    prompt: String,
}

/// Request for lyrics generation
#[derive(Debug, Deserialize)]
struct LyricsGenerationRequest {
    topic: String,
    #[serde(default)]
    style: String,
}

/// Metadata extracted from the lyrics generation output
struct LyricsMetadata {
    duration: u32,
    bpm: u32,
    style: String,
}

/// Parse the lyrics generation output, extracting the metadata block and lyrics text.
/// Returns (Option<LyricsMetadata>, String) where the string is the lyrics without the metadata block.
fn parse_lyrics_output(full_text: &str) -> (Option<LyricsMetadata>, String) {
    let start_marker = "[[METADATA]]";
    let end_marker = "[[END_METADATA]]";

    let start_pos = full_text.find(start_marker);
    let end_pos = full_text.find(end_marker);

    match (start_pos, end_pos) {
        (Some(start), Some(end)) if end > start => {
            let meta_block = &full_text[start + start_marker.len()..end];
            let lyrics = full_text[end + end_marker.len()..].trim().to_string();

            let mut duration: Option<u32> = None;
            let mut bpm: Option<u32> = None;
            let mut style: Option<String> = None;

            for line in meta_block.lines() {
                let line = line.trim();
                if line.starts_with("DURATION:") {
                    if let Some(val) = line.strip_prefix("DURATION:") {
                        duration = val.trim().parse().ok();
                    }
                } else if line.starts_with("BPM:") {
                    if let Some(val) = line.strip_prefix("BPM:") {
                        bpm = val.trim().parse().ok();
                    }
                } else if line.starts_with("STYLE:") {
                    if let Some(val) = line.strip_prefix("STYLE:") {
                        style = Some(val.trim().to_string());
                    }
                }
            }

            let metadata = match (duration, bpm, style) {
                (Some(d), Some(b), Some(s)) => Some(LyricsMetadata {
                    duration: d,
                    bpm: b,
                    style: s,
                }),
                _ => None,
            };

            (metadata, lyrics)
        }
        _ => {
            // No metadata block found, return the full text as lyrics
            (None, full_text.trim().to_string())
        }
    }
}

/// Single song entry for the list endpoint
#[derive(Debug, Serialize, Clone)]
pub struct SongEntry {
    filename: String,
    song_name: String,
    artist: String,
    tags: Vec<String>,
    created_at: String,
    file_size_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    mp4_filename: Option<String>,
    has_thumbnail: bool,
    accepted: bool,
}

/// Response for fetching a single song's details
#[derive(Debug, Serialize)]
struct SongDetails {
    song_name: String,
    artist: String,
    tags: Vec<String>,
    prompt: String,
    lyrics: String,
    #[serde(flatten)]
    metadata_fields: serde_json::Map<String, serde_json::Value>,
}

/// Metadata saved alongside the MP3
#[derive(Debug, Serialize, Deserialize)]
struct SongMetadata {
    song_name: String,
    artist: String,
    #[serde(default)]
    tags: Vec<String>,
    prompt: String,
    lyrics: String,
    duration: u32,
    bpm: u32,
    model: String,
    filename: String,
    created_at: String,
    file_size_bytes: usize,
}

/// ACEMusic API request payload
#[derive(Debug, Serialize)]
struct AceMusicRequest {
    model: String,
    prompt: String,
    lyrics: String,
    messages: Vec<AceMessage>,
    stream: bool,
    audio_config: AudioConfig,
}

#[derive(Debug, Serialize)]
struct AceMessage {
    role: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct AudioConfig {
    format: String,
    vocal_language: String,
    duration: u32,
    bpm: u32,
}

/// App state shared across handlers
struct AppState {
    api_key: Option<String>,
    output_dir: String,
    accepted_dir: String,
    thumbnail_client: thumbnail_client::ThumbnailClient,
    /// Public base URL for external access (e.g., "https://roach.gy/music-creator").
    /// Used as the fallback for playlist URLs when no `base_url` query param is provided.
    public_url: String,
    /// Use local AceStep API instead of cloud API
    local_api: bool,
    /// Local API base URL (e.g., "http://localhost:8001")
    local_api_url: String,
    /// Admin state for passkey auth and song management
    admin: admin::AdminState,
}

// Embed static files at compile time so deployment only needs the binary
static INDEX_HTML: &str = include_str!("../static/index.html");
static ACCEPTED_HTML: &str = include_str!("../static/accepted.html");
static FAVICON_SVG: &[u8] = include_bytes!("../static/favicon.svg");

async fn index() -> impl axum::response::IntoResponse {
    Html(INDEX_HTML.to_string()).into_response()
}

async fn accepted_page() -> impl axum::response::IntoResponse {
    Html(ACCEPTED_HTML.to_string()).into_response()
}

async fn favicon() -> impl axum::response::IntoResponse {
    (
        axum::http::StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "image/svg+xml")],
        FAVICON_SVG,
    )
        .into_response()
}

/// SSE handler for song generation endpoint.
/// Streams progress events while the API generates the song.
async fn generate(
    state: axum::extract::State<Arc<AppState>>,
    Json(req): Json<GenerateRequest>,
) -> Response {
    use axum::http::StatusCode;

    // Validate required fields
    if req.lyrics.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, Json(ErrorResponse {
            error: "Lyrics are required".to_string(),
        })).into_response();
    }
    if req.prompt.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, Json(ErrorResponse {
            error: "Style prompt is required".to_string(),
        })).into_response();
    }

    // Branch based on API mode
    if state.local_api {
        if let Err(error) = validate_local_generation_settings(&req) {
            return (StatusCode::BAD_REQUEST, Json(ErrorResponse { error })).into_response();
        }
        generate_local(state, req)
    } else {
        generate_cloud(state, req)
    }
}

/// Cloud API generation (ACEMusic cloud)
fn generate_cloud(
    state: axum::extract::State<Arc<AppState>>,
    req: GenerateRequest,
) -> Response {
    use axum::http::StatusCode;

    // Check API key
    let api_key = match &state.api_key {
        Some(key) => key.clone(),
        None => {
            let error_json = serde_json::json!({"error": "ACESTEP_API_KEY environment variable is not set"});
            let escaped_json = error_json.to_string()
                .replace("\\", "\\\\")
                .replace("\n", "\\n")
                .replace("\r", "\\r");
            let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
            let done_event = "event: done\ndata: {}\n\n".to_string();
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [
                    ("Content-Type", "text/event-stream"),
                    ("Cache-Control", "no-cache"),
                    ("Connection", "keep-alive"),
                    ("X-Accel-Buffering", "no"),
                ],
                axum::body::Body::from(error_event + &done_event),
            ).into_response();
        }
    };

    // Build the API payload
    let payload = AceMusicRequest {
        model: "acemusic/acestep-v15-turbo".to_string(),
        prompt: req.prompt.clone(),
        lyrics: req.lyrics.clone(),
        messages: vec![AceMessage {
            role: "user".to_string(),
            content: req.lyrics.clone(),
        }],
        stream: true,
        audio_config: AudioConfig {
            format: "mp3".to_string(),
            vocal_language: "en".to_string(),
            duration: req.duration,
            bpm: req.bpm,
        },
    };

    // Log the request
    let lyrics_preview: String = req.lyrics.chars().take(100).collect();
    println!("\n============================================================");
    println!("📤 SENDING PAYLOAD TO CLOUD API");
    println!("============================================================");
    println!("Model: {}", payload.model);
    println!("Prompt (style tags): {}", payload.prompt);
    println!("Lyrics (first 100 chars): {}...", lyrics_preview);
    println!(
        "Audio Config: format=mp3, vocal_language=en, duration={}, bpm={}",
        req.duration, req.bpm
    );
    println!("URL: {}/v1/chat/completions", BASE_URL);
    println!("============================================================\n");

    // Build headers
    let mut api_headers = HeaderMap::new();
    api_headers.insert(
        "Authorization",
        format!("Bearer {}", api_key)
            .parse()
            .expect("Bearer token should parse"),
    );
    api_headers.insert(
        "Content-Type",
        "application/json"
            .parse()
            .expect("Content-Type should parse"),
    );

    // Create an SSE stream channel
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(32);

    let output_dir = state.output_dir.clone();
    let accepted_dir = state.accepted_dir.clone();
    let song_name = req.song_name.clone();
    let artist = req.artist.clone();
    let tags = normalize_tags(req.tags.clone());
    let prompt = req.prompt.clone();
    let lyrics = req.lyrics.clone();
    let duration = req.duration;
    let bpm = req.bpm;

    // Spawn a task to run the generation and stream progress
    tokio::spawn(async move {
        // Send started event
        let started_json = serde_json::json!({"message": "Connecting to ACEMusic API..."});
        let escaped_json = started_json.to_string()
            .replace("\\", "\\\\")
            .replace("\n", "\\n")
            .replace("\r", "\\r");
        let started_event = format!("event: started\ndata: {}\n\n", escaped_json);
        if tx.send(started_event).await.is_err() {
            return;
        }

        // Send the request to ACEMusic API with streaming
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(600))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let url = format!("{}/v1/chat/completions", BASE_URL);

        let response = match client
            .post(&url)
            .headers(api_headers)
            .json(&payload)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                let error_json = serde_json::json!({"error": format!("Request failed: {}", e)});
                let escaped_json = error_json.to_string()
                    .replace("\\", "\\\\")
                    .replace("\n", "\\n")
                    .replace("\r", "\\r");
                let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                let _ = tx.send(error_event).await;
                return;
            }
        };

        let status = response.status();
        if status.as_u16() != 200 {
            let error_json = serde_json::json!({"error": format!("API error: {}", status.as_u16())});
            let escaped_json = error_json.to_string()
                .replace("\\", "\\\\")
                .replace("\n", "\\n")
                .replace("\r", "\\r");
            let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
            let _ = tx.send(error_event).await;
            return;
        }

        // Send generating event
        let generating_json = serde_json::json!({"message": "Generating audio..."});
        let escaped_json = generating_json.to_string()
            .replace("\\", "\\\\")
            .replace("\n", "\\n")
            .replace("\r", "\\r");
        let generating_event = format!("event: generating\ndata: {}\n\n", escaped_json);
        if tx.send(generating_event).await.is_err() {
            return;
        }

        // Stream the response line-by-line and extract audio chunks
        let mut audio_chunks = Vec::new();
        let mut chunk_count = 0u32;
        let mut buffer = String::new();

        let mut stream = response.bytes_stream();
        while let Some(chunk_result) = tokio_stream::StreamExt::next(&mut stream).await {
            match chunk_result {
                Ok(bytes) => {
                    let text = String::from_utf8_lossy(&bytes);
                    buffer.push_str(&text);

                    // Process complete lines
                    while let Some(newline_pos) = buffer.find('\n') {
                        let line = buffer.drain(..=newline_pos).collect::<String>();
                        
                        // Skip comments
                        if line.trim_start().starts_with(':') {
                            continue;
                        }

                        // Parse SSE data lines
                        if let Some(data_str) = line.trim_end().strip_prefix("data: ") {
                            // Check for stream end
                            if data_str.trim() == "[DONE]" {
                                break;
                            }

                            // Parse JSON chunk
                            if let Ok(chunk) = serde_json::from_str::<serde_json::Value>(data_str) {
                                // Extract audio data from choices
                                if let Some(choices) = chunk.get("choices").and_then(|c| c.as_array()) {
                                    let mut new_chunks = Vec::new();
                                    for choice in choices {
                                        extract_audio_from_value(choice, &mut new_chunks);
                                    }
                                    if !new_chunks.is_empty() {
                                        chunk_count += 1;
                                        audio_chunks.extend(new_chunks);
                                        
                                        // Estimate progress: each chunk is ~3-5 seconds of audio
                                        // For a 180s song at ~4s per chunk, that's ~45 chunks
                                        let estimated_total = (duration as f32 / 4.0).ceil() as u32;
                                        let percentage = ((chunk_count as f32 / estimated_total as f32) * 100.0).min(95.0) as u32;
                                        
                                        let progress_json = serde_json::json!({
                                            "chunk": chunk_count,
                                            "percentage": percentage
                                        });
                                        let escaped_json = progress_json.to_string()
                                            .replace("\\", "\\\\")
                                            .replace("\n", "\\n")
                                            .replace("\r", "\\r");
                                        let progress_event = format!("event: progress\ndata: {}\n\n", escaped_json);
                                        if tx.send(progress_event).await.is_err() {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    let error_json = serde_json::json!({"error": format!("Failed to read response: {}", e)});
                    let escaped_json = error_json.to_string()
                        .replace("\\", "\\\\")
                        .replace("\n", "\\n")
                        .replace("\r", "\\r");
                    let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                    let _ = tx.send(error_event).await;
                    return;
                }
            }
        }

        if audio_chunks.is_empty() {
            let error_json = serde_json::json!({"error": "No audio data found in response"});
            let escaped_json = error_json.to_string()
                .replace("\\", "\\\\")
                .replace("\n", "\\n")
                .replace("\r", "\\r");
            let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
            let _ = tx.send(error_event).await;
            return;
        }

        // Combine and decode audio
        let combined_audio = audio_chunks.join("");
        let clean_audio = if combined_audio.contains(',') {
            combined_audio
                .splitn(2, ',')
                .nth(1)
                .unwrap_or(&combined_audio)
                .to_string()
        } else {
            combined_audio
        };

        let audio_bytes = match BASE64.decode(&clean_audio) {
            Ok(b) => b,
            Err(e) => {
                let error_json = serde_json::json!({"error": format!("Failed to decode audio: {}", e)});
                let escaped_json = error_json.to_string()
                    .replace("\\", "\\\\")
                    .replace("\n", "\\n")
                    .replace("\r", "\\r");
                let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                let _ = tx.send(error_event).await;
                return;
            }
        };

        // Sanitize filename
        let safe_name: String = song_name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '_' || c == '-' || c == ' ' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let safe_name = safe_name.trim().to_string();
        let safe_name = if safe_name.is_empty() {
            "generated_song".to_string()
        } else {
            safe_name.replace(' ', "_")
        };
        let filename = format!("{}.mp3", safe_name);

        // Check if this song already exists in the accepted directory
        let accepted_mp3_path = PathBuf::from(&accepted_dir).join(&filename);
        if accepted_mp3_path.exists() {
            let error_json = serde_json::json!({"error": format!("A song with the name \"{}\" has already been accepted and cannot be overwritten.", song_name)});
            let escaped_json = error_json.to_string()
                .replace("\\", "\\\\")
                .replace("\n", "\\n")
                .replace("\r", "\\r");
            let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
            let _ = tx.send(error_event).await;
            return;
        }

        // Ensure output directory exists
        fs::create_dir_all(&output_dir).unwrap_or_else(|_| ());

        // Save the MP3 file
        let filepath = PathBuf::from(&output_dir).join(&filename);
        if let Err(e) = fs::write(&filepath, &audio_bytes) {
            let error_json = serde_json::json!({"error": format!("Failed to save file: {}", e)});
            let escaped_json = error_json.to_string()
                .replace("\\", "\\\\")
                .replace("\n", "\\n")
                .replace("\r", "\\r");
            let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
            let _ = tx.send(error_event).await;
            return;
        }

        // Embed ID3 tags
        if let Err(e) = embed_id3_tags(
            &filepath,
            &song_name,
            &artist,
            &prompt,
            &lyrics,
        ) {
            eprintln!("⚠️  Warning: Failed to embed ID3 tags: {}", e);
        } else {
            println!("🏷️  ID3 tags embedded in {}", filename);
        }

        // Save metadata JSON
        let metadata = SongMetadata {
            song_name,
            artist,
            tags,
            prompt,
            lyrics,
            duration,
            bpm,
            model: "acemusic/acestep-v15-turbo".to_string(),
            filename: filename.clone(),
            created_at: Utc::now().to_rfc3339(),
            file_size_bytes: audio_bytes.len(),
        };

        let metadata_path = PathBuf::from(&output_dir).join(format!("{}.json", safe_name));
        if let Err(e) = fs::write(
            &metadata_path,
            serde_json::to_string_pretty(&metadata).unwrap_or_default(),
        ) {
            eprintln!("⚠️  Warning: Failed to save metadata: {}", e);
        }

        // Sync the m3u playlist with the new song
        sync_m3u_playlist(&PathBuf::from(&output_dir));

        // Send done event
        let done_json = serde_json::json!({
            "message": "Song generated successfully",
            "filename": filename,
            "size": audio_bytes.len()
        });
        let escaped_json = done_json.to_string()
            .replace("\\", "\\\\")
            .replace("\n", "\\n")
            .replace("\r", "\\r");
        let done_event = format!("event: done\ndata: {}\n\n", escaped_json);
        let _ = tx.send(done_event).await;
    });

    // Build the SSE response body from the channel receiver
    use tokio_stream::wrappers::ReceiverStream;
    use tokio_stream::StreamExt;
    let receiver_stream = ReceiverStream::new(rx);
    let body = axum::body::Body::from_stream(receiver_stream.map(|msg| {
        Ok::<_, std::convert::Infallible>(msg)
    }));

    (
        StatusCode::OK,
        [
            ("Content-Type", "text/event-stream"),
            ("Cache-Control", "no-cache"),
            ("Connection", "keep-alive"),
            ("X-Accel-Buffering", "no"),
        ],
        body,
    )
        .into_response()
}

/// Local AceStep API generation
fn generate_local(
    state: axum::extract::State<Arc<AppState>>,
    req: GenerateRequest,
) -> Response {
    use axum::http::StatusCode;

    let local_api_url = state.local_api_url.clone();
    let output_dir = state.output_dir.clone();
    let accepted_dir = state.accepted_dir.clone();
    let song_name = req.song_name.clone();
    let artist = req.artist.clone();
    let tags = normalize_tags(req.tags.clone());
    let prompt = req.prompt.clone();
    let lyrics = req.lyrics.clone();
    let duration = req.duration;
    let bpm = req.bpm;
    let model = req.local_model.clone();
    let inference_steps = req.inference_steps;
    let guidance_scale = if model == "acestep-v15-turbo" {
        None
    } else {
        req.guidance_scale
    };

    let lyrics_preview: String = lyrics.chars().take(100).collect();
    println!("\n============================================================");
    println!("📤 SENDING PAYLOAD TO LOCAL API");
    println!("============================================================");
    println!("Prompt (style tags): {}", prompt);
    println!("Lyrics (first 100 chars): {}...", lyrics_preview);
    println!(
        "Model: {}, steps: {:?}, guidance scale: {:?}",
        model, inference_steps, guidance_scale
    );
    println!("Duration: {}, BPM: {}", duration, bpm);
    println!("URL: {}", local_api_url);
    println!("============================================================\n");

    let (tx, rx) = tokio::sync::mpsc::channel::<String>(32);

    tokio::spawn(async move {
        // Send started event
        let started_json = serde_json::json!({"message": "Connecting to local AceStep API..."});
        let escaped_json = started_json.to_string()
            .replace("\\", "\\\\")
            .replace("\n", "\\n")
            .replace("\r", "\\r");
        let started_event = format!("event: started\ndata: {}\n\n", escaped_json);
        if tx.send(started_event).await.is_err() {
            return;
        }

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(600))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        // Step 1: Submit task via /release_task
        let release_url = format!("{}/release_task", local_api_url);
        let release_payload = LocalReleaseTaskRequest {
            prompt: prompt.clone(),
            lyrics: lyrics.clone(),
            model: Some(model),
            thinking: true,
            inference_steps,
            guidance_scale,
            batch_size: 1,
        };

        let release_response = match client
            .post(&release_url)
            .header("Content-Type", "application/json")
            .json(&release_payload)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                let error_json = serde_json::json!({"error": format!("Failed to connect to local API: {}", e)});
                let escaped_json = error_json.to_string()
                    .replace("\\", "\\\\")
                    .replace("\n", "\\n")
                    .replace("\r", "\\r");
                let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                let _ = tx.send(error_event).await;
                return;
            }
        };

        let status = release_response.status();
        if status.as_u16() != 200 {
            let error_json = serde_json::json!({"error": format!("Local API error: {}", status.as_u16())});
            let escaped_json = error_json.to_string()
                .replace("\\", "\\\\")
                .replace("\n", "\\n")
                .replace("\r", "\\r");
            let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
            let _ = tx.send(error_event).await;
            return;
        }

        let release_body = match release_response.text().await {
            Ok(t) => t,
            Err(e) => {
                let error_json = serde_json::json!({"error": format!("Failed to read release response: {}", e)});
                let escaped_json = error_json.to_string()
                    .replace("\\", "\\\\")
                    .replace("\n", "\\n")
                    .replace("\r", "\\r");
                let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                let _ = tx.send(error_event).await;
                return;
            }
        };

        println!("📥 Release task response: {}", release_body);

        // Parse the response - try both formats
        let task_id: Option<String> = {
            // Try standard format first: {"data": {"task_id": "..."}}
            if let Ok(resp) = serde_json::from_str::<LocalReleaseTaskResponse>(&release_body) {
                if let Some(data) = resp.data {
                    if let Some(id) = data.id {
                        Some(id)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                // Try raw JSON parsing for alternative formats
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&release_body) {
                    // Try data.task_id
                    if let Some(id) = val.get("data").and_then(|d| d.get("task_id")).and_then(|i| i.as_str()) {
                        Some(id.to_string())
                    }
                    // Try data.id
                    else if let Some(id) = val.get("data").and_then(|d| d.get("id")).and_then(|i| i.as_str()) {
                        Some(id.to_string())
                    }
                    // Try top-level task_id
                    else if let Some(id) = val.get("task_id").and_then(|i| i.as_str()) {
                        Some(id.to_string())
                    }
                    // Try top-level id
                    else if let Some(id) = val.get("id").and_then(|i| i.as_str()) {
                        Some(id.to_string())
                    }
                    else {
                        None
                    }
                } else {
                    None
                }
            }
        };

        let task_id = match task_id {
            Some(id) => id,
            None => {
                let error_json = serde_json::json!({"error": format!("No task_id in response: {}", release_body)});
                let escaped_json = error_json.to_string()
                    .replace("\\", "\\\\")
                    .replace("\n", "\\n")
                    .replace("\r", "\\r");
                let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                let _ = tx.send(error_event).await;
                return;
            }
        };

        println!("✅ Task submitted: {}", task_id);

        // Send generating event
        let generating_json = serde_json::json!({"message": "Generating audio..."});
        let escaped_json = generating_json.to_string()
            .replace("\\", "\\\\")
            .replace("\n", "\\n")
            .replace("\r", "\\r");
        let generating_event = format!("event: generating\ndata: {}\n\n", escaped_json);
        if tx.send(generating_event).await.is_err() {
            return;
        }

        // Step 2: Poll /query_result until task is complete
        let query_url = format!("{}/query_result", local_api_url);
        let mut audio_file_path = String::new();
        let max_attempts = 300; // 5 minutes at 1s intervals
        let mut attempts = 0;

        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            attempts += 1;

            if attempts % 10 == 0 {
                let progress_json = serde_json::json!({
                    "chunk": attempts,
                    "percentage": ((attempts as f32 / max_attempts as f32) * 95.0).min(95.0) as u32,
                    "message": format!("Waiting for generation... (attempt {}/{})", attempts, max_attempts)
                });
                let escaped_json = progress_json.to_string()
                    .replace("\\", "\\\\")
                    .replace("\n", "\\n")
                    .replace("\r", "\\r");
                let progress_event = format!("event: progress\ndata: {}\n\n", escaped_json);
                let _ = tx.send(progress_event).await;
            }

            if attempts > max_attempts {
                let error_json = serde_json::json!({"error": "Generation timed out after 5 minutes"});
                let escaped_json = error_json.to_string()
                    .replace("\\", "\\\\")
                    .replace("\n", "\\n")
                    .replace("\r", "\\r");
                let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                let _ = tx.send(error_event).await;
                return;
            }

            let query_payload = LocalQueryResultRequest {
                task_id_list: vec![task_id.clone()],
            };

            let query_response = match client
                .post(&query_url)
                .header("Content-Type", "application/json")
                .json(&query_payload)
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(e) => {
                    eprintln!("⚠️  Query failed, retrying: {}", e);
                    continue;
                }
            };

            let query_body = match query_response.text().await {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("⚠️  Failed to read query response: {}", e);
                    continue;
                }
            };

            // Parse result from response
            // Format: {"data": [{"task_id": "...", "result": "json string", "status": 0/1/2, ...}]}
            println!("📥 Query result response (attempt {}): {}", attempts, query_body);

            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&query_body) {
                // data is a list of task results
                let data_arr = val.get("data").and_then(|d| d.as_array());
                
                if let Some(data_arr) = data_arr {
                    for task_result in data_arr {
                        let task_status = task_result.get("status").and_then(|s| s.as_i64()).unwrap_or(0);
                        let result_str = task_result.get("result").and_then(|r| r.as_str());
                        
                        println!("📋 Task status: {}, result: {:?}", task_status, result_str);
                        
                        if let Some(result_json_str) = result_str {
                            // Parse the result JSON string (contains file info)
                            if let Ok(results) = serde_json::from_str::<serde_json::Value>(result_json_str) {
                                println!("📋 Parsed result: {}", results);
                                if let Some(arr) = results.as_array() {
                                    for item in arr {
                                        let status = item.get("status").and_then(|s| s.as_i64()).unwrap_or(0);
                                        println!("📋 Item status: {}, file: {:?}", status, item.get("file"));
                                        if status == 1 {
                                            // Success!
                                            if let Some(file) = item.get("file").and_then(|f| f.as_str()) {
                                                audio_file_path = file.to_string();
                                                break;
                                            }
                                        } else if status == 2 {
                                            // Failed
                                            let error_msg = item.get("error").and_then(|e| e.as_str()).unwrap_or("Unknown error");
                                            let error_json = serde_json::json!({"error": format!("Generation failed: {}", error_msg)});
                                            let escaped_json = error_json.to_string()
                                                .replace("\\", "\\\\")
                                                .replace("\n", "\\n")
                                                .replace("\r", "\\r");
                                            let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                                            let _ = tx.send(error_event).await;
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                        
                        // Also check the top-level status for failure
                        if task_status == 2 {
                            let error_msg = task_result.get("progress_text").and_then(|e| e.as_str()).unwrap_or("Unknown error");
                            let error_json = serde_json::json!({"error": format!("Generation failed: {}", error_msg)});
                            let escaped_json = error_json.to_string()
                                .replace("\\", "\\\\")
                                .replace("\n", "\\n")
                                .replace("\r", "\\r");
                            let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                            let _ = tx.send(error_event).await;
                            return;
                        }
                    }
                }
            }

            if !audio_file_path.is_empty() {
                break;
            }
        }

        if audio_file_path.is_empty() {
            let error_json = serde_json::json!({"error": "No audio file path returned"});
            let escaped_json = error_json.to_string()
                .replace("\\", "\\\\")
                .replace("\n", "\\n")
                .replace("\r", "\\r");
            let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
            let _ = tx.send(error_event).await;
            return;
        }

        println!("✅ Audio file path: {}", audio_file_path);

        // Step 3: Download audio
        // The `file` field may be a relative URL (/v1/audio?path=...) or a raw file path
        let audio_url = if audio_file_path.starts_with("/v1/audio") {
            format!("{}{}", local_api_url, audio_file_path)
        } else if audio_file_path.starts_with("http") {
            audio_file_path.clone()
        } else {
            format!("{}/v1/audio?path={}", local_api_url, url_encode(&audio_file_path))
        };
        
        let download_response = match client.get(&audio_url).send().await {
            Ok(resp) => resp,
            Err(e) => {
                let error_json = serde_json::json!({"error": format!("Failed to download audio: {}", e)});
                let escaped_json = error_json.to_string()
                    .replace("\\", "\\\\")
                    .replace("\n", "\\n")
                    .replace("\r", "\\r");
                let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                let _ = tx.send(error_event).await;
                return;
            }
        };

        let download_status = download_response.status();
        if download_status.as_u16() != 200 {
            let error_json = serde_json::json!({"error": format!("Download failed with status: {}", download_status.as_u16())});
            let escaped_json = error_json.to_string()
                .replace("\\", "\\\\")
                .replace("\n", "\\n")
                .replace("\r", "\\r");
            let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
            let _ = tx.send(error_event).await;
            return;
        }

        let audio_bytes = match download_response.bytes().await {
            Ok(b) => b.to_vec(),
            Err(e) => {
                let error_json = serde_json::json!({"error": format!("Failed to read audio data: {}", e)});
                let escaped_json = error_json.to_string()
                    .replace("\\", "\\\\")
                    .replace("\n", "\\n")
                    .replace("\r", "\\r");
                let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                let _ = tx.send(error_event).await;
                return;
            }
        };

        println!("✅ Downloaded {} bytes of audio", audio_bytes.len());

        // Sanitize filename
        let safe_name: String = song_name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '_' || c == '-' || c == ' ' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let safe_name = safe_name.trim().to_string();
        let safe_name = if safe_name.is_empty() {
            "generated_song".to_string()
        } else {
            safe_name.replace(' ', "_")
        };
        let filename = format!("{}.mp3", safe_name);

        // Check if this song already exists in the accepted directory
        let accepted_mp3_path = PathBuf::from(&accepted_dir).join(&filename);
        if accepted_mp3_path.exists() {
            let error_json = serde_json::json!({"error": format!("A song with the name \"{}\" has already been accepted and cannot be overwritten.", song_name)});
            let escaped_json = error_json.to_string()
                .replace("\\", "\\\\")
                .replace("\n", "\\n")
                .replace("\r", "\\r");
            let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
            let _ = tx.send(error_event).await;
            return;
        }

        // Ensure output directory exists
        fs::create_dir_all(&output_dir).unwrap_or_else(|_| ());

        // Save the MP3 file
        let filepath = PathBuf::from(&output_dir).join(&filename);
        if let Err(e) = fs::write(&filepath, &audio_bytes) {
            let error_json = serde_json::json!({"error": format!("Failed to save file: {}", e)});
            let escaped_json = error_json.to_string()
                .replace("\\", "\\\\")
                .replace("\n", "\\n")
                .replace("\r", "\\r");
            let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
            let _ = tx.send(error_event).await;
            return;
        }

        // Embed ID3 tags
        if let Err(e) = embed_id3_tags(
            &filepath,
            &song_name,
            &artist,
            &prompt,
            &lyrics,
        ) {
            eprintln!("⚠️  Warning: Failed to embed ID3 tags: {}", e);
        } else {
            println!("🏷️  ID3 tags embedded in {}", filename);
        }

        // Save metadata JSON
        let metadata = SongMetadata {
            song_name,
            artist,
            tags,
            prompt,
            lyrics,
            duration,
            bpm,
            model: "acestep-v15-turbo".to_string(),
            filename: filename.clone(),
            created_at: Utc::now().to_rfc3339(),
            file_size_bytes: audio_bytes.len(),
        };

        let metadata_path = PathBuf::from(&output_dir).join(format!("{}.json", safe_name));
        if let Err(e) = fs::write(
            &metadata_path,
            serde_json::to_string_pretty(&metadata).unwrap_or_default(),
        ) {
            eprintln!("⚠️  Warning: Failed to save metadata: {}", e);
        }

        // Sync the m3u playlist with the new song
        sync_m3u_playlist(&PathBuf::from(&output_dir));

        // Send done event
        let done_json = serde_json::json!({
            "message": "Song generated successfully",
            "filename": filename,
            "size": audio_bytes.len()
        });
        let escaped_json = done_json.to_string()
            .replace("\\", "\\\\")
            .replace("\n", "\\n")
            .replace("\r", "\\r");
        let done_event = format!("event: done\ndata: {}\n\n", escaped_json);
        let _ = tx.send(done_event).await;
    });

    // Build the SSE response body from the channel receiver
    use tokio_stream::wrappers::ReceiverStream;
    use tokio_stream::StreamExt;
    let receiver_stream = ReceiverStream::new(rx);
    let body = axum::body::Body::from_stream(receiver_stream.map(|msg| {
        Ok::<_, std::convert::Infallible>(msg)
    }));

    (
        StatusCode::OK,
        [
            ("Content-Type", "text/event-stream"),
            ("Cache-Control", "no-cache"),
            ("Connection", "keep-alive"),
            ("X-Accel-Buffering", "no"),
        ],
        body,
    )
        .into_response()
}

/// Simple URL encoder for file paths
fn url_encode(path: &str) -> String {
    let mut encoded = String::new();
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                encoded.push(b as char);
            }
            _ => {
                encoded.push_str(&format!("%{:02X}", b));
            }
        }
    }
    encoded
}


/// Recursively extract audio data from a JSON value
fn extract_audio_from_value(value: &serde_json::Value, chunks: &mut Vec<String>) {
    // Check for "audio" field
    if let Some(audio) = value.get("audio") {
        match audio {
            serde_json::Value::String(s) => {
                if !s.is_empty() {
                    chunks.push(s.clone());
                }
            }
            serde_json::Value::Object(obj) => {
                if let Some(data) = obj.get("data").and_then(|d| d.as_str()) {
                    if !data.is_empty() {
                        chunks.push(data.to_string());
                    }
                }
            }
            serde_json::Value::Array(arr) => {
                for item in arr {
                    if let serde_json::Value::Object(obj) = item {
                        // Check for audio_url
                        if let Some(audio_url) = obj.get("audio_url") {
                            if let Some(url) = audio_url.get("url").and_then(|u| u.as_str()) {
                                if !url.is_empty() {
                                    chunks.push(url.to_string());
                                    continue;
                                }
                            }
                        }
                        // Check for data field
                        if let Some(data) = obj.get("data").and_then(|d| d.as_str()) {
                            if !data.is_empty() {
                                chunks.push(data.to_string());
                            }
                        }
                    } else if let serde_json::Value::String(s) = item {
                        if !s.is_empty() {
                            chunks.push(s.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Recurse into delta and message objects
    for key in &["delta", "message"] {
        if let Some(sub) = value.get(key) {
            extract_audio_from_value(sub, chunks);
        }
    }
}

/// Embed ID3 tags into the MP3 file
fn embed_id3_tags(
    filepath: &PathBuf,
    title: &str,
    artist: &str,
    comment: &str,
    lyrics: &str,
) -> Result<()> {
    let mut tag = match Tag::read_from_path(filepath) {
        Ok(t) => t,
        Err(id3::Error {
            kind: id3::ErrorKind::NoTag,
            ..
        }) => Tag::new(),
        Err(e) => return Err(e.into()),
    };

    tag.set_title(title.to_string());
    tag.set_artist(artist.to_string());

    // Add comment frame (COMM) - truncate to 300 chars
    let comment_text: String = comment.chars().take(300).collect();
    let comment_frame = Frame::with_content(
        "COMM",
        Content::Comment(Comment {
            lang: "eng".to_string(),
            description: "Style Prompt".to_string(),
            text: comment_text,
        }),
    );
    tag.add_frame(comment_frame);

    // Add unsynchronized lyrics frame (USLT)
    let lyrics_frame = Frame::with_content(
        "USLT",
        Content::Lyrics(Id3Lyrics {
            lang: "eng".to_string(),
            description: "Lyrics".to_string(),
            text: lyrics.to_string(),
        }),
    );
    tag.add_frame(lyrics_frame);

    tag.write_to_path(filepath, Version::Id3v24)?;
    Ok(())
}

/// Build M3U playlist content for all MP4 videos in the output directory.
/// Uses HTTP URLs so the playlist can be imported into Apple TV apps (IPTV Player, Infuse, VLC).
fn build_mp4_playlist_content(output_dir: &PathBuf, base_url: &str) -> String {
    if !output_dir.exists() {
        return "#EXTM3U\n".to_string();
    }

    // Collect MP4 filenames from JSON metadata files
    let mut entries: Vec<(String, String, String)> = Vec::new(); // (song_name, artist, mp4_filename)

    if let Ok(dir_entries) = fs::read_dir(output_dir) {
        for entry in dir_entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Ok(content) = fs::read_to_string(&path) {
                    if let Ok(metadata) = serde_json::from_str::<SongMetadata>(&content) {
                        let safe_name = metadata.filename.trim_end_matches(".mp3");
                        let mp4_filename = format!("{}.mp4", safe_name);
                        let mp4_path = output_dir.join(&mp4_filename);
                        if mp4_path.exists() {
                            entries.push((
                                metadata.song_name.clone(),
                                metadata.artist.clone(),
                                mp4_filename,
                            ));
                        }
                    }
                }
            }
        }
    }

    // Sort by filename (alphabetically by song)
    entries.sort_by(|a, b| a.2.cmp(&b.2));

    // Build M3U content with #EXTM3U header and #EXTINF metadata
    let mut lines = Vec::new();
    lines.push("#EXTM3U".to_string());
    for (song_name, artist, mp4_filename) in &entries {
        let title = if artist != "Unknown" && !artist.is_empty() {
            format!("{} - {}", artist, song_name)
        } else {
            song_name.clone()
        };
        let url = format!("{}/download/{}", base_url.trim_end_matches('/'), mp4_filename);
        lines.push(format!("#EXTINF:-1,{}", title));
        lines.push(url);
    }

    lines.join("\n") + "\n"
}

/// Serve the MP4 M3U playlist for download/import.
/// Prefers the `base_url` query parameter (from the browser's current context) so that
/// host, protocol, and base path always match what the user sees. Falls back to server
/// headers + config when the parameter is absent.
async fn get_mp4_playlist(
    state: axum::extract::State<Arc<AppState>>,
    _headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    use axum::http::StatusCode;

    // Prefer the browser-provided base URL; fall back to the configured public URL
    let base_url = query.get("base_url")
        .cloned()
        .unwrap_or_else(|| state.public_url.clone());

    let output_dir = PathBuf::from(&state.output_dir);
    let contents = build_mp4_playlist_content(&output_dir, &base_url);

    // Also save to disk for local access
    let m3u_path = output_dir.join("playlist-mp4.m3u");
    if let Err(e) = fs::write(&m3u_path, &contents) {
        eprintln!("⚠️  Warning: Failed to write playlist-mp4.m3u: {}", e);
    }

    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        "Content-Type",
        "audio/x-mpegurl"
            .parse()
            .expect("Content-Type should parse"),
    );
    response_headers.insert(
        "Content-Disposition",
        "attachment; filename=\"playlist-mp4.m3u\""
            .parse()
            .expect("Content-Disposition should parse"),
    );
    (StatusCode::OK, response_headers, Body::from(contents)).into_response()
}

/// Build M3U playlist content for all MP4 videos in the accepted directory.
fn build_accepted_playlist_content(accepted_dir: &PathBuf, base_url: &str) -> String {
    if !accepted_dir.exists() {
        return "#EXTM3U\n".to_string();
    }

    let mut entries: Vec<(String, String, String)> = Vec::new();

    if let Ok(dir_entries) = fs::read_dir(accepted_dir) {
        for entry in dir_entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Ok(content) = fs::read_to_string(&path) {
                    if let Ok(metadata) = serde_json::from_str::<SongMetadata>(&content) {
                        let safe_name = metadata.filename.trim_end_matches(".mp3");
                        let mp4_filename = format!("{}.mp4", safe_name);
                        let mp4_path = accepted_dir.join(&mp4_filename);
                        if mp4_path.exists() {
                            entries.push((
                                metadata.song_name.clone(),
                                metadata.artist.clone(),
                                mp4_filename,
                            ));
                        }
                    }
                }
            }
        }
    }

    entries.sort_by(|a, b| a.2.cmp(&b.2));

    let mut lines = Vec::new();
    lines.push("#EXTM3U".to_string());
    for (song_name, artist, mp4_filename) in &entries {
        let title = if artist != "Unknown" && !artist.is_empty() {
            format!("{} - {}", artist, song_name)
        } else {
            song_name.clone()
        };
        let url = format!("{}/accepted/{}", base_url.trim_end_matches('/'), mp4_filename);
        lines.push(format!("#EXTINF:-1,{}", title));
        lines.push(url);
    }

    lines.join("\n") + "\n"
}

/// Serve the accepted songs MP4 M3U playlist for download/import.
async fn get_accepted_playlist(
    state: axum::extract::State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    use axum::http::StatusCode;

    let base_url = query.get("base_url")
        .cloned()
        .unwrap_or_else(|| state.public_url.clone());

    let accepted_dir = PathBuf::from(&state.accepted_dir);
    let contents = build_accepted_playlist_content(&accepted_dir, &base_url);

    // Save to disk for local access
    fs::create_dir_all(&accepted_dir).unwrap_or_else(|_| ());
    let m3u_path = accepted_dir.join("playlist-mp4.m3u");
    if let Err(e) = fs::write(&m3u_path, &contents) {
        eprintln!("⚠️  Warning: Failed to write accepted playlist-mp4.m3u: {}", e);
    }

    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        "Content-Type",
        "audio/x-mpegurl"
            .parse()
            .expect("Content-Type should parse"),
    );
    response_headers.insert(
        "Content-Disposition",
        "attachment; filename=\"playlist-accepted-mp4.m3u\""
            .parse()
            .expect("Content-Disposition should parse"),
    );
    (StatusCode::OK, response_headers, Body::from(contents)).into_response()
}

/// Sync the m3u playlist file with all MP3 files in the output directory.
/// Generates a simple m3u format (one absolute path per line) for Liquidsoap compatibility.
/// No #EXTM3U header or #EXTINF metadata lines — just raw paths.
pub fn sync_m3u_playlist(output_dir: &PathBuf) {
    let m3u_path = output_dir.join("playlist.m3u");

    // Get the absolute path of the output directory
    let abs_output_dir = match std::fs::canonicalize(output_dir) {
        Ok(p) => p,
        Err(_) => output_dir.clone(),
    };

    // Collect filenames from JSON metadata files
    let mut filenames: Vec<String> = Vec::new();
    let mut known_filenames = std::collections::HashSet::new();

    if let Ok(entries) = fs::read_dir(&abs_output_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Ok(content) = fs::read_to_string(&path) {
                    if let Ok(metadata) = serde_json::from_str::<SongMetadata>(&content) {
                        let mp3_path = abs_output_dir.join(&metadata.filename);
                        if mp3_path.exists() {
                            known_filenames.insert(metadata.filename.clone());
                            filenames.push(metadata.filename.clone());
                        }
                    }
                }
            }
        }
    }

    // Find orphan MP3s (no matching JSON metadata)
    let mut orphan_filenames: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(&abs_output_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("mp3") {
                let filename = path.file_name().and_then(|f| f.to_str()).unwrap_or("").to_string();
                if filename.is_empty() || filename == "playlist.m3u" {
                    continue;
                }
                if known_filenames.contains(&filename) {
                    continue;
                }
                orphan_filenames.push(filename);
            }
        }
    }

    // Append orphans after metadata-backed songs
    filenames.extend(orphan_filenames);

    // Build simple m3u content — one absolute path per line, no metadata
    let mut lines = Vec::new();
    for filename in &filenames {
        let abs_path = abs_output_dir.join(filename);
        if let Some(path_str) = abs_path.to_str() {
            lines.push(path_str.to_string());
        }
    }

    if let Err(e) = fs::write(&m3u_path, lines.join("\n") + "\n") {
        eprintln!("⚠️  Warning: Failed to write playlist.m3u: {}", e);
    } else {
        println!("🎵 Playlist synced: {} songs in playlist.m3u", filenames.len());
    }
}

/// Serve a file with HTTP Range request support for video streaming.
fn serve_file_with_range(filepath: &PathBuf, filename: &str, headers: &HeaderMap) -> Response {
    use axum::http::StatusCode;

    let file = match fs::File::open(filepath) {
        Ok(f) => f,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorResponse {
            error: "Failed to read file".to_string(),
        })).into_response(),
    };
    let file_len = match file.metadata() {
        Ok(m) => m.len(),
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorResponse {
            error: "Failed to read file metadata".to_string(),
        })).into_response(),
    };

    // Determine content type based on file extension
    let content_type = if filename.ends_with(".mp4") {
        "video/mp4"
    } else if filename.ends_with(".png") {
        "image/png"
    } else if filename.ends_with(".json") {
        "application/json"
    } else {
        "audio/mpeg"
    };

    // Check for Range header
    if let Some(range_header) = headers.get("Range") {
        if let Ok(range_str) = range_header.to_str() {
            if let Some(range_bytes) = range_str.strip_prefix("bytes=") {
                let parts: Vec<&str> = range_bytes.split('-').collect();
                let (start, end) = if parts.len() == 2 {
                    if let Ok(start) = parts[0].parse::<u64>() {
                        // "bytes=start-end" or "bytes=start-" (open-ended)
                        let end = if parts[1].is_empty() {
                            // Open-ended range: bytes=500- means from 500 to end of file
                            file_len.saturating_sub(1)
                        } else if let Ok(end) = parts[1].parse::<u64>() {
                            end.min(file_len.saturating_sub(1))
                        } else {
                            file_len.saturating_sub(1)
                        };
                        (start, end)
                    } else if parts[0].is_empty() {
                        // Suffix range: bytes=-500 means last 500 bytes
                        if let Ok(suffix_len) = parts[1].parse::<u64>() {
                            let suffix_len = suffix_len.min(file_len);
                            let start = file_len - suffix_len;
                            (start, file_len.saturating_sub(1))
                        } else {
                            (0, file_len.saturating_sub(1))
                        }
                    } else {
                        (0, file_len.saturating_sub(1))
                    }
                } else {
                    (0, file_len.saturating_sub(1))
                };

                if start <= end {
                    let content_length = end.saturating_sub(start) + 1;

                    let mut file = file;
                    let _ = file.seek(std::io::SeekFrom::Start(start));
                    let mut buffer = Vec::with_capacity(content_length as usize);
                    let _ = file.take(content_length).read_to_end(&mut buffer);

                    let mut resp_headers = HeaderMap::new();
                    resp_headers.insert(
                        "Content-Type",
                        content_type.parse().expect("Content-Type should parse"),
                    );
                    resp_headers.insert(
                        "Content-Range",
                        format!("bytes {}-{}/{}", start, end, file_len)
                            .parse().expect("Content-Range should parse"),
                    );
                    resp_headers.insert(
                        "Content-Length",
                        content_length.to_string().parse().expect("Content-Length should parse"),
                    );
                    resp_headers.insert(
                        "Accept-Ranges",
                        "bytes".parse().expect("Accept-Ranges should parse"),
                    );
                    return (StatusCode::PARTIAL_CONTENT, resp_headers, Body::from(buffer)).into_response();
                }
            }
        }
    }

    // No Range header — serve the entire file
    let mut file = file;
    let mut buffer = Vec::with_capacity(file_len as usize);
    if file.read_to_end(&mut buffer).is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorResponse {
            error: "Failed to read file".to_string(),
        })).into_response();
    }

    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(
        "Content-Type",
        content_type.parse().expect("Content-Type should parse"),
    );
    resp_headers.insert(
        "Content-Disposition",
        format!("inline; filename=\"{}\"", filename)
            .parse().expect("Content-Disposition should parse"),
    );
    resp_headers.insert(
        "Content-Length",
        file_len.to_string().parse().expect("Content-Length should parse"),
    );
    resp_headers.insert(
        "Accept-Ranges",
        "bytes".parse().expect("Accept-Ranges should parse"),
    );
    (StatusCode::OK, resp_headers, Body::from(buffer)).into_response()
}

async fn download_file(
    state: axum::extract::State<Arc<AppState>>,
    Path(filename): Path<String>,
    headers: HeaderMap,
) -> Response {
    use axum::http::StatusCode;

    let filepath = PathBuf::from(&state.output_dir).join(&filename);

    if !filepath.exists() {
        return (StatusCode::NOT_FOUND, Json(ErrorResponse {
            error: "File not found".to_string(),
        })).into_response();
    }

    serve_file_with_range(&filepath, &filename, &headers)
}

/// Helper: scan a directory for song metadata and build SongEntry items
pub fn scan_songs_in_dir(dir: &PathBuf, accepted: bool) -> Vec<SongEntry> {
    let mut songs = Vec::new();

    if !dir.exists() {
        return songs;
    }

    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Ok(content) = fs::read_to_string(&path) {
                    if let Ok(metadata) = serde_json::from_str::<SongMetadata>(&content) {
                        let mp3_path = dir.join(&metadata.filename);
                        if mp3_path.exists() {
                            let file_size = mp3_path.metadata().ok().map(|m| m.len() as usize).unwrap_or(metadata.file_size_bytes);

                            let safe_name = metadata.filename.trim_end_matches(".mp3");
                            let mp4_filename = format!("{}.mp4", safe_name);
                            let mp4_exists = dir.join(&mp4_filename).exists();
                            let mp4_filename_field = if mp4_exists {
                                Some(mp4_filename)
                            } else {
                                None
                            };

                            let thumbnail_path = dir.join(format!("{}.png", safe_name));
                            let has_thumbnail = thumbnail_path.exists();

                            songs.push(SongEntry {
                                filename: metadata.filename.clone(),
                                song_name: metadata.song_name,
                                artist: metadata.artist,
                                tags: normalize_tags(metadata.tags),
                                created_at: metadata.created_at,
                                file_size_bytes: file_size,
                                mp4_filename: mp4_filename_field,
                                has_thumbnail,
                                accepted,
                            });
                        }
                    }
                }
            }
        }
    }

    songs
}

async fn list_files(
    state: axum::extract::State<Arc<AppState>>,
) -> Response {
    use axum::http::StatusCode;

    let output_dir = PathBuf::from(&state.output_dir);
    let accepted_dir = PathBuf::from(&state.accepted_dir);

    let mut songs = Vec::new();
    songs.extend(scan_songs_in_dir(&output_dir, false));
    songs.extend(scan_songs_in_dir(&accepted_dir, true));

    // Sort by accepted first, then by created_at descending
    songs.sort_by(|a, b| {
        b.accepted.cmp(&a.accepted)
            .then_with(|| b.created_at.cmp(&a.created_at))
    });

    (StatusCode::OK, Json(songs)).into_response()
}

/// Fetch full details (prompt, lyrics) for a single song from its JSON metadata.
/// Checks both output/ and accepted/ directories.
async fn get_song_details(
    state: axum::extract::State<Arc<AppState>>,
    Path(filename): Path<String>,
) -> Response {
    use axum::http::StatusCode;

    let output_dir = PathBuf::from(&state.output_dir);
    let accepted_dir = PathBuf::from(&state.accepted_dir);

    // Check output/ first, then accepted/
    let json_path = output_dir.join(&filename).with_extension("json");
    let json_path = if json_path.exists() {
        json_path
    } else {
        accepted_dir.join(&filename).with_extension("json")
    };

    if !json_path.exists() {
        return (StatusCode::NOT_FOUND, Json(ErrorResponse {
            error: "Song metadata not found".to_string(),
        })).into_response();
    }

    match fs::read_to_string(&json_path) {
        Ok(content) => {
            match serde_json::from_str::<SongMetadata>(&content) {
                Ok(metadata) => {
                    let mut metadata_fields = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&content)
                        .unwrap_or_default();
                    for field in ["song_name", "artist", "tags", "prompt", "lyrics"] {
                        metadata_fields.remove(field);
                    }
                    (StatusCode::OK, Json(SongDetails {
                        song_name: metadata.song_name,
                        artist: metadata.artist,
                        tags: normalize_tags(metadata.tags),
                        prompt: metadata.prompt,
                        lyrics: metadata.lyrics,
                        metadata_fields,
                    })).into_response()
                }
                Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorResponse {
                    error: "Failed to parse metadata".to_string(),
                })).into_response(),
            }
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorResponse {
            error: "Failed to read metadata file".to_string(),
        })).into_response(),
    }
}

/// Accept a song: move it from output/ to accepted/.
/// Moves MP3, JSON, PNG, and MP4 files if they exist.
async fn accept_song(
    state: axum::extract::State<Arc<AppState>>,
    Path(filename): Path<String>,
) -> Response {
    use axum::http::StatusCode;

    let output_dir = PathBuf::from(&state.output_dir);
    let accepted_dir = PathBuf::from(&state.accepted_dir);

    // Validate the MP3 exists in output/
    let mp3_path = output_dir.join(&filename);
    if !mp3_path.exists() {
        return (StatusCode::NOT_FOUND, Json(ErrorResponse {
            error: "Song not found in output directory".to_string(),
        })).into_response();
    }

    // Check if already accepted
    let accepted_mp3_path = accepted_dir.join(&filename);
    if accepted_mp3_path.exists() {
        return (StatusCode::CONFLICT, Json(ErrorResponse {
            error: "Song is already accepted".to_string(),
        })).into_response();
    }

    // Create accepted directory if needed
    fs::create_dir_all(&accepted_dir).unwrap_or_else(|e| {
        eprintln!("Failed to create accepted directory: {}", e);
    });

    let safe_name = filename.trim_end_matches(".mp3");
    let mut moved_files = Vec::new();
    let mut errors = Vec::new();

    // Move MP3
    if mp3_path.exists() {
        match fs::rename(&mp3_path, accepted_dir.join(&filename)) {
            Ok(_) => moved_files.push("MP3".to_string()),
            Err(e) => errors.push(format!("MP3: {}", e)),
        }
    }

    // Move JSON metadata
    let json_path = output_dir.join(format!("{}.json", safe_name));
    if json_path.exists() {
        match fs::rename(&json_path, accepted_dir.join(format!("{}.json", safe_name))) {
            Ok(_) => moved_files.push("JSON".to_string()),
            Err(e) => errors.push(format!("JSON: {}", e)),
        }
    }

    // Move PNG thumbnail
    let png_path = output_dir.join(format!("{}.png", safe_name));
    if png_path.exists() {
        match fs::rename(&png_path, accepted_dir.join(format!("{}.png", safe_name))) {
            Ok(_) => moved_files.push("PNG".to_string()),
            Err(e) => errors.push(format!("PNG: {}", e)),
        }
    }

    // Move MP4 video
    let mp4_path = output_dir.join(format!("{}.mp4", safe_name));
    if mp4_path.exists() {
        match fs::rename(&mp4_path, accepted_dir.join(format!("{}.mp4", safe_name))) {
            Ok(_) => moved_files.push("MP4".to_string()),
            Err(e) => errors.push(format!("MP4: {}", e)),
        }
    }

    if moved_files.is_empty() {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorResponse {
            error: "Failed to move any files".to_string(),
        })).into_response();
    }

    println!("✅ Accepted song: {} (moved: {:?})", filename, moved_files);
    if !errors.is_empty() {
        eprintln!("⚠️  Accept warnings: {:?}", errors);
    }

    let resp = serde_json::json!({
        "message": format!("Song accepted. Moved files: {}", moved_files.join(", ")),
        "moved_files": moved_files,
    });
    (StatusCode::OK, Json(resp)).into_response()
}

/// Download a file from the accepted directory with Range request support.
async fn download_accepted_file(
    state: axum::extract::State<Arc<AppState>>,
    Path(filename): Path<String>,
    headers: HeaderMap,
) -> Response {
    use axum::http::StatusCode;

    let filepath = PathBuf::from(&state.accepted_dir).join(&filename);

    if !filepath.exists() {
        return (StatusCode::NOT_FOUND, Json(ErrorResponse {
            error: "File not found in accepted directory".to_string(),
        })).into_response();
    }

    serve_file_with_range(&filepath, &filename, &headers)
}

/// SSE handler for thumbnail generation endpoint.
/// Streams progress events while the Python text-to-image service generates the thumbnail.
/// Accepts an optional JSON body with a user-provided prompt.
async fn generate_thumbnail_endpoint(
    state: axum::extract::State<Arc<AppState>>,
    Path(filename): Path<String>,
    body: axum::extract::Json<Option<ThumbnailRequest>>,
) -> Response {
    use axum::http::StatusCode;

    let output_dir = PathBuf::from(&state.output_dir);
    let mp3_path = output_dir.join(&filename);

    if !mp3_path.exists() {
        return (StatusCode::NOT_FOUND, Json(ThumbnailErrorResponse {
            error: "MP3 file not found".to_string(),
        })).into_response();
    }

    // Load song metadata
    let safe_name = filename.trim_end_matches(".mp3").to_string();
    let metadata_path = output_dir.join(format!("{}.json", safe_name));
    let (song_name, artist, style) = if let Ok(content) = fs::read_to_string(&metadata_path) {
        if let Ok(metadata) = serde_json::from_str::<SongMetadata>(&content) {
            (metadata.song_name, metadata.artist, metadata.prompt)
        } else {
            (safe_name.clone(), "Unknown".to_string(), String::new())
        }
    } else {
        (safe_name.clone(), "Unknown".to_string(), String::new())
    };

    // Check if thumbnail already exists
    let thumbnail_path = output_dir.join(format!("{}.png", safe_name));
    if thumbnail_path.exists() {
        let thumb_filename = format!("{}.png", safe_name);
        let escaped_json = serde_json::json!({"thumbnail_filename": thumb_filename}).to_string();
        let existing_event = format!("event: existing\ndata: {}\n\n", escaped_json);
        let done_event = "event: done\ndata: {}\n\n".to_string();
        return (
            StatusCode::OK,
            [
                ("Content-Type", "text/event-stream"),
                ("Cache-Control", "no-cache"),
                ("Connection", "keep-alive"),
                ("X-Accel-Buffering", "no"),
            ],
            axum::body::Body::from(existing_event + &done_event),
        ).into_response();
    }

    // Create an SSE stream channel
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(32);

    let client = state.thumbnail_client.clone();
    let output_dir_clone = output_dir.clone();
    let safe_name_for_task = safe_name.clone();
    let song_name_for_task = song_name.clone();
    let artist_for_task = artist.clone();
    let style_for_task = style.clone();

    let user_prompt = body.0.and_then(|r| if r.prompt.is_empty() { None } else { Some(r.prompt) });

    // Spawn a task to run the generation and stream progress from the Python service
    tokio::spawn(async move {
        let prompt = if let Some(user_prompt) = user_prompt {
            user_prompt
        } else {
            thumbnail_client::build_prompt(&song_name_for_task, &artist_for_task, &style_for_task)
        };

        // Create a channel for progress events from the client
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel::<thumbnail_client::ThumbnailProgress>(32);

        // Spawn the actual generation task
        let gen_client = client.clone();
        let gen_output_dir = output_dir_clone.clone();
        let gen_safe_name = safe_name_for_task.clone();
        let mut gen_task = tokio::spawn(async move {
            gen_client.generate_and_stream(&prompt, &gen_safe_name, &gen_output_dir, &progress_tx).await
        });

        // Forward progress events from the Python service to the frontend SSE stream
        let mut gen_result = None;
        loop {
            tokio::select! {
                result = &mut gen_task => {
                    gen_result = Some(result);
                    break;
                }
                Some(progress) = progress_rx.recv() => {
                    let sse_event = match &progress {
                        thumbnail_client::ThumbnailProgress::Queued { message } => {
                            let json = serde_json::json!({"message": message});
                            let escaped = json.to_string().replace("\\", "\\\\").replace("\n", "\\n").replace("\r", "\\r");
                            format!("event: started\ndata: {}\n\n", escaped)
                        }
                        thumbnail_client::ThumbnailProgress::Starting { message } => {
                            let json = serde_json::json!({"message": message});
                            let escaped = json.to_string().replace("\\", "\\\\").replace("\n", "\\n").replace("\r", "\\r");
                            format!("event: generating\ndata: {}\n\n", escaped)
                        }
                        thumbnail_client::ThumbnailProgress::Generating { step, total_steps, percentage } => {
                            let json = serde_json::json!({"step": step, "total_steps": total_steps, "percentage": percentage});
                            let escaped = json.to_string().replace("\\", "\\\\").replace("\n", "\\n").replace("\r", "\\r");
                            format!("event: progress\ndata: {}\n\n", escaped)
                        }
                        thumbnail_client::ThumbnailProgress::Completed { filename } => {
                            let json = serde_json::json!({"thumbnail_filename": filename});
                            let escaped = json.to_string().replace("\\", "\\\\").replace("\n", "\\n").replace("\r", "\\r");
                            format!("event: done\ndata: {}\n\n", escaped)
                        }
                        thumbnail_client::ThumbnailProgress::Error { message } => {
                            let json = serde_json::json!({"error": message});
                            let escaped = json.to_string().replace("\\", "\\\\").replace("\n", "\\n").replace("\r", "\\r");
                            format!("event: error\ndata: {}\n\n", escaped)
                        }
                    };
                    if tx.send(sse_event).await.is_err() {
                        break;
                    }
                }
                else => break,
            }
        }

        // If we exited the loop without a done/error event, handle the final result
        if let Some(result) = gen_result {
            match result {
                Ok(Ok(_)) => {
                    // Already sent done event via progress stream
                }
                Ok(Err(e)) => {
                    let error_json = serde_json::json!({"error": e.to_string()});
                    let escaped_json = error_json.to_string()
                        .replace("\\", "\\\\")
                        .replace("\n", "\\n")
                        .replace("\r", "\\r");
                    let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                    let _ = tx.send(error_event).await;
                }
                Err(e) => {
                    let error_json = serde_json::json!({"error": e.to_string()});
                    let escaped_json = error_json.to_string()
                        .replace("\\", "\\\\")
                        .replace("\n", "\\n")
                        .replace("\r", "\\r");
                    let error_event = format!("event: error\ndata: {}\n\n", escaped_json);
                    let _ = tx.send(error_event).await;
                }
            }
        }
    });

    // Build the SSE response body from the channel receiver
    use tokio_stream::wrappers::ReceiverStream;
    use tokio_stream::StreamExt;
    let receiver_stream = ReceiverStream::new(rx);
    let body = axum::body::Body::from_stream(receiver_stream.map(|msg| {
        Ok::<_, std::convert::Infallible>(msg)
    }));

    (
        StatusCode::OK,
        [
            ("Content-Type", "text/event-stream"),
            ("Cache-Control", "no-cache"),
            ("Connection", "keep-alive"),
            ("X-Accel-Buffering", "no"),
        ],
        body,
    )
        .into_response()
}

/// Request body for video conversion.
#[derive(Debug, serde::Deserialize)]
struct ConvertRequest {
    /// Optional song title to overlay on the video.
    #[serde(default)]
    title: Option<String>,
}

async fn convert_to_video(
    state: axum::extract::State<Arc<AppState>>,
    Path(filename): Path<String>,
    Json(req): Json<ConvertRequest>,
) -> Response {
    use axum::http::StatusCode;

    let output_dir = PathBuf::from(&state.output_dir);
    let accepted_dir = PathBuf::from(&state.accepted_dir);

    // Check output/ first, then accepted/
    let mp3_path = output_dir.join(&filename);
    let (mp3_path, target_dir) = if mp3_path.exists() {
        (mp3_path, &output_dir)
    } else {
        let accepted_path = accepted_dir.join(&filename);
        if !accepted_path.exists() {
            return (StatusCode::NOT_FOUND, Json(ConvertErrorResponse {
                error: "MP3 file not found".to_string(),
            })).into_response();
        }
        (accepted_path, &accepted_dir)
    };

    // Convert MP3 to MP4 using FFmpeg with waveform visualization and optional title
    let title = req.title.filter(|t| !t.trim().is_empty());
    match convert_mp3_to_mp4(&mp3_path, target_dir, title.as_deref()) {
        Ok(mp4_filename) => {
            // Sync the MP4 playlist on disk with the configured public URL
            // (the endpoint regenerates with the correct URL on download)
            let (playlist_content, m3u_path) = if target_dir == &output_dir {
                let content = build_mp4_playlist_content(&output_dir, &state.public_url);
                (content, output_dir.join("playlist-mp4.m3u"))
            } else {
                let content = build_accepted_playlist_content(&accepted_dir, &state.public_url);
                (content, accepted_dir.join("playlist-mp4.m3u"))
            };
            let _ = fs::write(&m3u_path, &playlist_content);
            (StatusCode::OK, Json(ConvertResponse {
                message: "Video created successfully".to_string(),
                mp4_filename,
            })).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(ConvertErrorResponse {
            error: e.to_string(),
        })).into_response(),
    }
}

/// SSE handler for lyrics generation endpoint
async fn generate_lyrics(
    Json(req): Json<LyricsGenerationRequest>,
) -> Response {
    use axum::http::StatusCode;
    use foundation_models::StreamEvent;

    // Validate the topic
    if req.topic.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, Json(ErrorResponse {
            error: "Topic is required".to_string(),
        })).into_response();
    }

    // Check model availability
    if !lyrics_gen::is_available() {
        let reason = lyrics_gen::availability_reason();
        return (StatusCode::SERVICE_UNAVAILABLE, Json(ErrorResponse {
            error: format!("Foundation Models unavailable: {}", reason),
        })).into_response();
    }

    // Create the lyrics generator
    let style = if req.style.trim().is_empty() {
        "pop, male vocal".to_string()
    } else {
        req.style.clone()
    };

    let generator = match lyrics_gen::LyricsGenerator::new(&req.topic, &style) {
        Ok(g) => g,
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorResponse {
                error: format!("Failed to create generation session: {}", e),
            })).into_response();
        }
    };

    // Log the request
    println!("\n============================================================");
    println!("📝 GENERATING LYRICS");
    println!("============================================================");
    println!("Topic: {}", req.topic);
    println!("Style: {}", style);
    println!("============================================================\n");

    // Create an SSE stream channel
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(32);

    // Spawn a task to run the blocking stream on a thread
    tokio::task::spawn_blocking(move || {
        use std::sync::mpsc;

        // Collect all chunks using a channel so the closure can be 'static
        let (chunk_tx, chunk_rx) = mpsc::channel::<String>();
        let error_tx = chunk_tx.clone();

        let result = generator.stream("Generate the lyrics now.", move |event| {
            match event {
                StreamEvent::Chunk(text) => {
                    let _ = chunk_tx.send(text.to_string());
                }
                StreamEvent::Replace(text) => {
                    let _ = chunk_tx.send(text.to_string());
                }
                StreamEvent::Error(e) => {
                    let _ = error_tx.send(format!("__ERROR__{}", e));
                }
                _ => {}
            }
        });

        // chunk_tx and error_tx were moved into the closure and dropped when stream() returned

        // Collect all chunks
        let mut full_text = String::new();
        let mut error_msg: Option<String> = None;
        for msg in chunk_rx.iter() {
            if let Some(err) = msg.strip_prefix("__ERROR__") {
                error_msg = Some(err.to_string());
            } else {
                full_text.push_str(&msg);
            }
        }

        if let Err(e) = result {
            error_msg.get_or_insert_with(|| e.to_string());
        }

        // Parse metadata and lyrics from the full text
        let (metadata, lyrics_text) = parse_lyrics_output(&full_text);

        // Send metadata event if we found any
        if let Some(meta) = metadata {
            let meta_json = serde_json::json!({
                "duration": meta.duration,
                "bpm": meta.bpm,
                "style": meta.style
            });
            let escaped_json = meta_json.to_string()
                .replace("\\", "\\\\")
                .replace("\n", "\\n")
                .replace("\r", "\\r");
            let meta_event = format!("event: metadata\ndata: {}\n\n", escaped_json);
            if tx.blocking_send(meta_event).is_err() {
                return;
            }
        }

        // Stream the lyrics text in chunks for real-time display
        let escaped_lyrics = lyrics_text.replace("\\", "\\\\").replace("\n", "\\n").replace("\r", "\\r");
        // Split into smaller chunks for streaming effect
        let chunk_size = 20; // characters per chunk
        let chars: Vec<char> = escaped_lyrics.chars().collect();
        for i in (0..chars.len()).step_by(chunk_size) {
            let end = (i + chunk_size).min(chars.len());
            let chunk: String = chars[i..end].iter().collect();
            let msg = format!("data: {}\n\n", chunk);
            if tx.blocking_send(msg).is_err() {
                break;
            }
            // Small delay to simulate streaming
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Send error if there was one
        if let Some(err) = error_msg {
            let err_event = format!("event: error\ndata: {{\"error\": \"{}\"}}\n\n", err);
            let _ = tx.blocking_send(err_event);
        }

        // Send done event
        let done_event = "event: done\ndata: {}\n\n".to_string();
        let _ = tx.blocking_send(done_event);

        // Drop the sender so the receiver stream ends
        drop(tx);
    });

    // Build the SSE response body from the channel receiver
    use tokio_stream::wrappers::ReceiverStream;
    use tokio_stream::StreamExt;
    let receiver_stream = ReceiverStream::new(rx);
    let body = axum::body::Body::from_stream(receiver_stream.map(|msg| {
        Ok::<_, std::convert::Infallible>(msg)
    }));

    (
        StatusCode::OK,
        [
            ("Content-Type", "text/event-stream"),
            ("Cache-Control", "no-cache"),
            ("Connection", "keep-alive"),
            ("X-Accel-Buffering", "no"),
        ],
        body,
    )
        .into_response()
}

#[tokio::main]
async fn main() -> Result<()> {
    // Parse CLI arguments
    let cli = CliArgs::parse();

    // Load .env file if it exists (lowest priority)
    let _ = dotenvy::dotenv();

    // API key priority: CLI arg > env var > .env file
    let api_key = cli
        .api_key
        .or_else(|| std::env::var("ACESTEP_API_KEY").ok());

    // Local API mode: CLI flag > env var
    let local_api = cli.local_api || std::env::var("LOCAL_API").map(|v| v == "1" || v.to_lowercase() == "true").unwrap_or(false);
    let local_api_url = if local_api {
        std::env::var("LOCAL_API_URL").unwrap_or_else(|_| cli.local_api_url.clone())
    } else {
        cli.local_api_url.clone()
    };

    // Port priority: CLI arg > env var > .env file > default
    let port = cli.port;

    // Resolve output directory relative to the project root (executable's parent)
    // rather than the current working directory, so it works regardless of where
    // you run the binary from.
    let project_root = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|p| p.to_path_buf()))
        // In debug builds, the exe is in target/debug/, so go up two levels to reach project root
        .and_then(|p| {
            if p.components().any(|c| c.as_os_str() == "debug" || c.as_os_str() == "release") {
                // p is target/debug/, go up to target/, then up again to project root
                p.parent().and_then(|p| p.parent()).map(|p| p.to_path_buf())
            } else {
                Some(p)
            }
        })
        // Fallback to current directory if we can't determine the project root
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    let output_dir_path = project_root.join(&cli.output_dir);
    let accepted_dir_path = project_root.join(&cli.accepted_dir);

    // Ensure output directory exists
    fs::create_dir_all(&output_dir_path).unwrap_or_else(|_| ());

    // Public URL for external access (e.g., "https://roach.gy/music-creator")
    // Used as the fallback for playlist URLs when accessed without a browser context.
    let public_url = std::env::var("MUSIC_CREATOR_PUBLIC_URL").unwrap_or_else(|_| {
        format!("http://localhost:{}", port)
    });

    // Admin RP-ID: domain for WebAuthn passkey authentication
    // Defaults to localhost for development; set via ADMIN_RP_ID env var for production
    let admin_rp_id = std::env::var("ADMIN_RP_ID").unwrap_or_else(|_| "localhost".to_string());
    let admin_json_path = project_root.join("admin.json");
    let admin_state = admin::AdminState::new(admin_rp_id, port, admin_json_path);

    let state = Arc::new(AppState {
        api_key,
        output_dir: output_dir_path.display().to_string(),
        accepted_dir: accepted_dir_path.display().to_string(),
        thumbnail_client: thumbnail_client::ThumbnailClient::new(),
        public_url,
        local_api,
        local_api_url: local_api_url.clone(),
        admin: admin_state,
    });

    // Initialize the m3u playlist on startup if output directory has songs
    sync_m3u_playlist(&output_dir_path);

    println!("🎵 Music Creator starting on http://localhost:{}", port);
    println!("📁 Output directory: {}", state.output_dir);
    println!("📁 Accepted directory: {}", state.accepted_dir);
    if state.local_api {
        println!("🔌 Using local AceStep API: {}", local_api_url);

        // Check if local server is reachable
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default();
        let is_reachable = client.get(&local_api_url).send().await.is_ok();
        if !is_reachable {
            println!("⚠️  Warning: Local AceStep API server is not reachable at {}", local_api_url);
            println!("   Song generation will fail. Start the local server first.");
        }
    } else {
        println!("☁️  Using ACEMusic cloud API");
    }

    // Log Foundation Models availability
    if lyrics_gen::is_available() {
        println!("✅ Foundation Models is available for lyrics generation");
    } else {
        println!("⚠️  Foundation Models is NOT available: {}", lyrics_gen::availability_reason());
        println!("   Lyrics generation will not work. Enable Apple Intelligence in System Settings.");
    }

    use axum::routing::put;
    // Build the router with all API routes
    let app = Router::new()
        .route("/", get(index))
        .route("/generate", post(generate))
        .route("/generate-lyrics", post(generate_lyrics))
        .route("/list", get(list_files))
        .route("/song/{filename}", get(get_song_details))
        .route("/download/{filename}", get(download_file))
        .route("/accept/{filename}", post(accept_song))
        .route("/accepted", get(accepted_page))
        .route("/accepted/{filename}", get(download_accepted_file))
        .route("/thumbnail/{filename}", post(generate_thumbnail_endpoint))
        .route("/convert/{filename}", post(convert_to_video))
        .route("/playlist-mp4.m3u", get(get_mp4_playlist))
        .route("/playlist-accepted.m3u", get(get_accepted_playlist))
        .route("/static/favicon.svg", get(favicon))
        // Admin routes
        .route("/admin/login", get(admin::admin_login_page))
        .route("/admin/register", get(admin::admin_register_page))
        .route("/admin/dashboard", get(admin::admin_dashboard_page))
        .route("/admin/upload", get(admin::admin_upload_page))
        .route("/admin/edit/{filename}", get(admin::admin_edit_page))
        .route("/admin/register/start", post(admin::register_start))
        .route("/admin/register/finish", post(admin::register_finish))
        .route("/admin/login/start", post(admin::login_start))
        .route("/admin/login/finish", post(admin::login_finish))
        .route("/admin/logout", get(admin::logout))
        .route("/admin/songs", get(admin::list_songs))
        .route("/admin/upload", post(admin::upload_song))
        .route("/admin/song/{filename}", put(admin::update_song).delete(admin::delete_song))
        .route("/admin/song/{filename}/move", post(admin::move_song))
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        )
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

#[cfg(test)]
mod tag_tests {
    use super::{
        normalize_tags, scan_songs_in_dir, validate_local_generation_settings, GenerateRequest,
        LocalReleaseTaskRequest, SongMetadata,
    };
    use std::{fs, path::PathBuf};
    use uuid::Uuid;

    #[test]
    fn normalizes_tags_by_trimming_and_deduplicating_case_insensitively() {
        let tags = normalize_tags(vec![
            " Jazz ".to_string(),
            "jazz".to_string(),
            "".to_string(),
            "   ".to_string(),
            "Rock".to_string(),
            " ROCK ".to_string(),
        ]);

        assert_eq!(tags, vec!["Jazz", "Rock"]);
    }

    #[test]
    fn legacy_sidecars_without_tags_deserialize_with_an_empty_tag_list() {
        let metadata: SongMetadata = serde_json::from_value(serde_json::json!({
            "song_name": "Old Song",
            "artist": "Old Artist",
            "prompt": "ambient",
            "lyrics": "",
            "duration": 180,
            "bpm": 120,
            "model": "legacy",
            "filename": "old_song.mp3",
            "created_at": "2025-01-01T00:00:00Z",
            "file_size_bytes": 0
        }))
        .unwrap();

        assert!(metadata.tags.is_empty());
    }

    #[test]
    fn directory_scan_includes_normalized_tags_in_list_entries() {
        let dir = std::env::temp_dir().join(format!("music_creator_tags_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("tagged_song.mp3"), []).unwrap();
        let metadata = SongMetadata {
            song_name: "Tagged Song".to_string(),
            artist: "Artist".to_string(),
            tags: vec![" Jazz ".to_string(), "jazz".to_string(), "Rock".to_string()],
            prompt: "ambient".to_string(),
            lyrics: String::new(),
            duration: 180,
            bpm: 120,
            model: "test".to_string(),
            filename: "tagged_song.mp3".to_string(),
            created_at: "2025-01-01T00:00:00Z".to_string(),
            file_size_bytes: 0,
        };
        fs::write(
            dir.join("tagged_song.json"),
            serde_json::to_string(&metadata).unwrap(),
        )
        .unwrap();

        let songs = scan_songs_in_dir(&PathBuf::from(&dir), false);

        assert_eq!(songs.len(), 1);
        assert_eq!(songs[0].tags, vec!["Jazz", "Rock"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn song_details_serialization_keeps_other_metadata_fields() {
        let details = super::SongDetails {
            song_name: "Tagged Song".to_string(),
            artist: "Artist".to_string(),
            tags: vec!["Jazz".to_string()],
            prompt: "ambient".to_string(),
            lyrics: String::new(),
            metadata_fields: serde_json::from_value(serde_json::json!({
                "duration": 180,
                "bpm": 120,
                "custom_field": "keep me"
            }))
            .unwrap(),
        };

        let value = serde_json::to_value(details).unwrap();

        assert_eq!(value["tags"], serde_json::json!(["Jazz"]));
        assert_eq!(value["duration"], 180);
        assert_eq!(value["bpm"], 120);
        assert_eq!(value["custom_field"], "keep me");
    }

    #[test]
    fn local_release_payload_includes_base_model_guidance_settings() {
        let payload = LocalReleaseTaskRequest {
            prompt: "warm indie pop with female vocals".to_string(),
            lyrics: "[verse]Hello".to_string(),
            model: Some("acestep-v15-base".to_string()),
            thinking: true,
            inference_steps: Some(60),
            guidance_scale: Some(6.0),
            batch_size: 1,
        };

        let value = serde_json::to_value(payload).unwrap();

        assert_eq!(value["model"], "acestep-v15-base");
        assert_eq!(value["inference_steps"], 60);
        assert_eq!(value["guidance_scale"], 6.0);
    }

    #[test]
    fn local_settings_accept_base_model_female_vocal_tuning_values() {
        let request = GenerateRequest {
            song_name: "Test Song".to_string(),
            artist: "Test Artist".to_string(),
            tags: Vec::new(),
            lyrics: "[verse]Hello".to_string(),
            prompt: "natural female vocals".to_string(),
            duration: 180,
            bpm: 120,
            local_model: "acestep-v15-base".to_string(),
            inference_steps: Some(60),
            guidance_scale: Some(6.0),
        };

        assert!(validate_local_generation_settings(&request).is_ok());
    }

    #[test]
    fn local_settings_reject_too_many_turbo_inference_steps() {
        let request = GenerateRequest {
            song_name: "Test Song".to_string(),
            artist: "Test Artist".to_string(),
            tags: Vec::new(),
            lyrics: "[verse]Hello".to_string(),
            prompt: "natural female vocals".to_string(),
            duration: 180,
            bpm: 120,
            local_model: "acestep-v15-turbo".to_string(),
            inference_steps: Some(60),
            guidance_scale: None,
        };

        assert!(validate_local_generation_settings(&request).is_err());
    }
}
