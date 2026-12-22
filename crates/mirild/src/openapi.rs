//! OpenAPI 3.1 description of the API, hand-written (a derive framework
//! would cost more dependencies than this one document).

use axum::Json;
use serde_json::{Value, json};

/// Every route the router serves, as `(method, path)`; a test keeps this,
/// the router and the document in sync.
pub const ROUTES: &[(&str, &str)] = &[
    ("get", "/healthz"),
    ("get", "/openapi.json"),
    ("get", "/v1/models"),
    ("post", "/v1/audio/transcriptions"),
    ("post", "/v1/chat/completions"),
    ("post", "/api/pull"),
    ("get", "/api/ps"),
    ("delete", "/api/delete"),
];

pub async fn spec() -> Json<Value> {
    Json(document())
}

fn ok(description: &str, content_type: &str, schema: Value) -> Value {
    json!({ "200": { "description": description, "content": { content_type: { "schema": schema } } } })
}

fn model_body() -> Value {
    json!({
        "required": true,
        "content": { "application/json": { "schema": {
            "type": "object",
            "properties": {
                "model": { "type": "string", "description": "name:tag, bare name, or legacy id", "examples": ["whisper:small"] },
                "stream": { "type": "boolean", "default": true }
            },
            "required": ["model"]
        } } }
    })
}

pub fn document() -> Value {
    let priority = json!({
        "name": "X-Miril-Priority", "in": "header", "required": false,
        "description": "`dictation` jumps the inference queue and pins its model against API-driven eviction.",
        "schema": { "type": "string", "enum": ["dictation", "api"] }
    });
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "mirild",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Miril engine daemon. OpenAI-compatible /v1, Ollama-style /api. Requests carrying a browser Origin outside [daemon] cors_origins, or a Host outside loopback/[daemon] allowed_hosts, get 403.",
            "license": { "name": "MIT", "identifier": "MIT" }
        },
        "servers": [{ "url": "http://127.0.0.1:7341" }],
        "paths": {
            "/healthz": { "get": {
                "summary": "Liveness, version, hardware tier",
                "responses": ok("Daemon is up", "application/json", json!({
                    "type": "object",
                    "properties": {
                        "status": { "const": "ok" }, "version": { "type": "string" },
                        "profile": { "enum": ["desktop", "server"] },
                        "tier": { "enum": ["T0", "T1", "T2", "T3", "T4"] },
                        "fingerprint": { "type": "string" }
                    }
                }))
            } },
            "/openapi.json": { "get": {
                "summary": "This document",
                "responses": ok("OpenAPI 3.1", "application/json", json!({ "type": "object" }))
            } },
            "/v1/models": { "get": {
                "summary": "Models that can serve requests now (pulled and allowed by routing)",
                "responses": ok("Model list", "application/json", json!({
                    "type": "object",
                    "properties": {
                        "object": { "const": "list" },
                        "data": { "type": "array", "items": { "type": "object", "properties": {
                            "id": { "type": "string" }, "object": { "const": "model" },
                            "owned_by": { "type": "string" },
                            "capability": { "enum": ["transcribe", "chat"] },
                            "local": { "type": "boolean" }
                        } } }
                    }
                }))
            } },
            "/v1/audio/transcriptions": { "post": {
                "summary": "Transcribe a WAV file (OpenAI-compatible)",
                "parameters": [priority],
                "requestBody": { "required": true, "content": { "multipart/form-data": { "schema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "contentMediaType": "audio/wav", "description": "WAV, any rate/channels; max [daemon] max_upload_mb" },
                        "model": { "type": "string", "description": "name:tag; empty, `whisper-1` or `default` = routing default" },
                        "response_format": { "enum": ["json", "text", "verbose_json"], "default": "json" },
                        "keep_alive": { "type": "string", "description": "e.g. 5m, 0, -1" },
                        "language": { "type": "string", "description": "ISO 639-1 code supported by the chosen model, or `auto` to detect" }
                    },
                    "required": ["file"]
                } } } },
                "responses": {
                    "200": {
                        "description": "Transcript. `Server-Timing` carries `load`, `queue`, `asr` ms, plus `ipc`, `prep`, `mel`, `encode`, `decode` for runner models.",
                        "content": {
                            "application/json": { "schema": { "type": "object", "properties": {
                                "text": { "type": "string" },
                                "language": { "type": "string" }, "duration": { "type": "number" },
                                "segments": { "type": "array", "items": { "type": "object" } }
                            } } },
                            "text/plain": { "schema": { "type": "string" } }
                        }
                    },
                    "400": { "description": "Bad field (format, unsupported language for the chosen model, keep_alive, missing file)" },
                    "403": { "description": "Routing policy forbids the named model" },
                    "404": { "description": "Model unknown or not pulled" },
                    "413": { "description": "Upload too large" },
                    "415": { "description": "Not a WAV file" },
                    "502": { "description": "Runner subprocess crashed (`runner_crashed`)" },
                    "503": { "description": "No model available, or not enough memory to load it" },
                    "504": { "description": "Runner subprocess timed out (`runner_timeout`)" }
                }
            } },
            "/v1/chat/completions": { "post": {
                "summary": "Chat completion (OpenAI-compatible; `stream` uses SSE)",
                "description": "Phase 3 serves the dictation polish backend as model `miril-polish`; GGUF chat models return 501 until the ggml runner (Phase 4).",
                "parameters": [priority],
                "requestBody": { "required": true, "content": { "application/json": { "schema": {
                    "type": "object",
                    "properties": {
                        "model": { "type": "string", "examples": ["miril-polish"] },
                        "messages": { "type": "array", "items": { "type": "object", "properties": {
                            "role": { "enum": ["system", "developer", "user", "assistant"] },
                            "content": { "type": ["string", "array"] }
                        }, "required": ["role", "content"] } },
                        "stream": { "type": "boolean", "default": false }
                    },
                    "required": ["model", "messages"]
                } } } },
                "responses": {
                    "200": { "description": "chat.completion, or text/event-stream of chat.completion.chunk ending in `[DONE]`",
                        "content": {
                            "application/json": { "schema": { "type": "object" } },
                            "text/event-stream": { "schema": { "type": "string" } }
                        } },
                    "403": { "description": "Routing policy forbids the provider" },
                    "501": { "description": "Model needs a Phase 4 runner" },
                    "503": { "description": "No chat provider configured" }
                }
            } },
            "/api/pull": { "post": {
                "summary": "Download a model from Hugging Face, resumable, SHA-256 verified",
                "requestBody": model_body(),
                "responses": {
                    "200": { "description": "NDJSON progress (`stream: true`) or a final status object",
                        "content": { "application/x-ndjson": { "schema": { "type": "object", "properties": {
                            "status": { "type": "string" }, "digest": { "type": "string" },
                            "total": { "type": "integer" }, "completed": { "type": "integer" },
                            "error": { "type": "string" }
                        } } } } },
                    "404": { "description": "Unknown model" },
                    "409": { "description": "Pull already running" }
                }
            } },
            "/api/ps": { "get": {
                "summary": "Models loaded in memory",
                "responses": ok("Resident models", "application/json", json!({
                    "type": "object",
                    "properties": { "models": { "type": "array", "items": { "type": "object", "properties": {
                        "name": { "type": "string" }, "size": { "type": "integer" },
                        "size_vram": { "type": "integer" }, "digest": { "type": "string" },
                        "expires_at": { "type": ["string", "null"], "format": "date-time", "description": "null = kept forever" },
                        "in_use": { "type": "boolean" },
                        "backend": { "type": "string", "description": "Runner compute backend (runner models only)" },
                        "device": { "type": "string", "description": "Runner compute device (runner models only)" },
                        "threads": { "type": "integer", "description": "Runner CPU thread count (runner models only)" },
                        "pid": { "type": "integer", "description": "Runner subprocess PID (runner models only)" }
                    } } } }
                }))
            } },
            "/api/delete": { "delete": {
                "summary": "Unload and delete a pulled model",
                "requestBody": model_body(),
                "responses": {
                    "200": { "description": "Deleted" },
                    "404": { "description": "Not pulled" },
                    "409": { "description": "Pull in progress" }
                }
            } }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_covers_every_route() {
        let doc = document();
        assert_eq!(doc["openapi"], "3.1.0");
        let paths = doc["paths"].as_object().unwrap();
        for (method, path) in ROUTES {
            assert!(
                paths[*path][*method].is_object(),
                "{method} {path} undocumented"
            );
        }
        let documented: usize = paths.values().map(|p| p.as_object().unwrap().len()).sum();
        assert_eq!(
            documented,
            ROUTES.len(),
            "document has routes the router lacks"
        );
    }
}
