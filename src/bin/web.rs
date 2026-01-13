// Use parts of Axum to build a web server
use axum::{
    extract::State,       // Get shared app data from the request
    http::StatusCode,     // Use HTTP status codes like 200 or 404
    response::Html,       // Send HTML as the reply
    routing::{get, post}, // Handle GET and POST requests
    Json,
    Router, // Set up routes for the server
};
use axum_extra::extract::cookie::{Cookie, SameSite};
use axum_extra::extract::CookieJar;
use serde::{Deserialize, Serialize}; // Change data to/from JSON
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering}; // Thread-safe counter
use std::sync::Arc; // Shared pointer for multiple threads
use tokio::sync::Mutex; // Lock for shared data in async code

// Shared app data
#[derive(Clone)]
struct AppState {
    ollama_url: String,                                   // URL of Ollama service
    client: reqwest::Client,                              // HTTP client to send requests
    histories: Arc<Mutex<HashMap<String, Vec<Message>>>>, // User chat history
}

// One chat message
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Message {
    role: String,    // "user" or "assistant"
    content: String, // The message text
}

// User’s chat request
#[derive(Deserialize)]
struct ChatRequest {
    message: String,
    system_role: Option<String>,
    model: Option<String>,
}

// AI’s chat reply
#[derive(Serialize)]
struct ChatResponse {
    response: String, // HTML rendered on the server
}

// Request sent to Ollama
#[derive(Serialize)]
struct OllamaRequest {
    model: String,
    prompt: String,
    system: Option<String>,
    stream: bool,
}

// Response from Ollama
#[derive(Deserialize)]
struct OllamaResponse {
    response: String,
}

// Ollama’s model list
#[derive(Deserialize)]
struct OllamaTagsResponse {
    models: Vec<OllamaModel>,
}

// Info about one model
#[derive(Deserialize)]
struct OllamaModel {
    name: String,
}

// Reply with model names
#[derive(Serialize)]
struct ModelsResponse {
    models: Vec<String>,
}

// Show the main HTML page
async fn index() -> Html<&'static str> {
    Html(include_str!("../web/index.html"))
}

// Handle POST /api/chat
async fn send_message(
    State(state): State<AppState>,
    jar: CookieJar,
    Json(req): Json<ChatRequest>,
) -> Result<(CookieJar, Json<ChatResponse>), (StatusCode, String)> {
    let model = req
        .model
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "granite4:latest".to_string());

    let (jar, session_id) = ensure_session(jar);

    let context = {
        let mut histories = state.histories.lock().await;
        let history = histories.entry(session_id.clone()).or_default();
        history.push(Message {
            role: "user".to_string(),
            content: req.message.clone(),
        });
        history
            .iter()
            .map(|m| format!("{}: {}", m.role, m.content))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let ollama_req = OllamaRequest {
        model,
        prompt: format!("{}\nassistant:", context),
        system: req.system_role,
        stream: false,
    };

    let response = state
        .client
        .post(format!("{}/api/generate", state.ollama_url))
        .json(&ollama_req)
        .send()
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to connect to Ollama: {}. Is it running?", e),
            )
        })?;

    if !response.status().is_success() {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("Ollama returned status: {}", response.status()),
        ));
    }

    let ollama_response = response.json::<OllamaResponse>().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to parse Ollama response: {}", e),
        )
    })?;

    {
        let mut histories = state.histories.lock().await;
        let history = histories.entry(session_id.clone()).or_default();
        history.push(Message {
            role: "assistant".to_string(),
            content: ollama_response.response.clone(),
        });
        trim_history(history);
    }

    let rendered = render_markdown(&ollama_response.response);

    Ok((
        jar,
        Json(ChatResponse {
            response: rendered,
        }),
    ))
}

// Handle POST /api/clear
async fn clear_history(State(state): State<AppState>, jar: CookieJar) -> (CookieJar, StatusCode) {
    let (jar, session_id) = ensure_session(jar);
    {
        let mut histories = state.histories.lock().await;
        histories.remove(&session_id);
    }
    (jar, StatusCode::OK)
}

// Handle GET /api/history
async fn get_history(
    State(state): State<AppState>,
    jar: CookieJar,
) -> (CookieJar, Json<Vec<Message>>) {
    let (jar, session_id) = ensure_session(jar);
    let history = {
        let histories = state.histories.lock().await;
        histories.get(&session_id).cloned().unwrap_or_default()
    };
    (jar, Json(history))
}

// Handle GET /api/models
async fn get_models(
    State(state): State<AppState>,
) -> Result<Json<ModelsResponse>, (StatusCode, String)> {
    let response = state
        .client
        .get(format!("{}/api/tags", state.ollama_url))
        .send()
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to connect to Ollama: {}", e),
            )
        })?;

    if !response.status().is_success() {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("Ollama returned status: {}", response.status()),
        ));
    }

    let tags_response = response.json::<OllamaTagsResponse>().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to parse Ollama response: {}", e),
        )
    })?;

    let model_names = tags_response.models.into_iter().map(|m| m.name).collect();

    Ok(Json(ModelsResponse {
        models: model_names,
    }))
}

// Main function
#[tokio::main]
async fn main() {
    let state = AppState {
        ollama_url: std::env::var("OLLAMA_URL")
            .unwrap_or_else(|_| "http://localhost:11434".to_string()),
        client: reqwest::Client::new(),
        histories: Arc::new(Mutex::new(HashMap::new())),
    };

    let app = Router::new()
        .route("/", get(index))
        .route("/api/chat", post(send_message))
        .route("/api/history", get(get_history))
        .route("/api/clear", post(clear_history))
        .route("/api/models", get(get_models))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000")
        .await
        .expect("Failed to bind to port 3000");

    println!("Omama Web UI running at http://127.0.0.1:3000");
    println!(
        "Using Ollama at: {}",
        std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://localhost:11434".to_string())
    );
    println!("Press Ctrl+C to stop");

    axum::serve(listener, app)
        .await
        .expect("Failed to start server");
}

// Make sure there is a session ID cookie
fn ensure_session(jar: CookieJar) -> (CookieJar, String) {
    if let Some(cookie) = jar.get("session_id").cloned() {
        return (jar, cookie.value().to_string());
    }

    let session_id = generate_session_id();
    let cookie = Cookie::build(("session_id", session_id.clone()))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .build();

    (jar.add(cookie), session_id)
}

// Create a session ID
fn generate_session_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{now:x}-{counter:x}")
}

// Keep chat history short
fn trim_history(history: &mut Vec<Message>) {
    const MAX_MESSAGES: usize = 50;
    if history.len() > MAX_MESSAGES {
        let remove_count = history.len() - MAX_MESSAGES;
        history.drain(0..remove_count);
    }
}

fn render_markdown(text: &str) -> String {
    let parser = pulldown_cmark::Parser::new(text);
    let mut html_output = String::new();
    pulldown_cmark::html::push_html(&mut html_output, parser);
    html_output
}
