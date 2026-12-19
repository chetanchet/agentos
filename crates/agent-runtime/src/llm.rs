use std::io;
use std::time::Duration;

use agent_common::net;
use serde_json::{json, Value};

use crate::tools::{self, ToolCall, ToolResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    OpenAI,
    Anthropic,
    Mock,
}

#[derive(Debug, Clone)]
pub struct LlmConfig {
    pub provider: Provider,
    pub api_url: String,
    pub api_key: String,
    pub model: String,
    pub timeout_secs: u64,
}

impl LlmConfig {
    pub fn from_env() -> Self {
        let raw_provider = std::env::var("AGENT_PROVIDER").unwrap_or_default();
        let api_url = std::env::var("AGENT_API_URL").unwrap_or_default();
        let api_key = std::env::var("AGENT_API_KEY")
            .or_else(|_| std::env::var("OPENAI_API_KEY"))
            .or_else(|_| std::env::var("ANTHROPIC_API_KEY"))
            .unwrap_or_default();

        let provider = match raw_provider.to_ascii_lowercase().as_str() {
            "anthropic" | "claude" => Provider::Anthropic,
            "mock" | "demo" => Provider::Mock,
            "openai" | "ollama" | "vllm" | "local" => Provider::OpenAI,
            _ if api_url.contains("anthropic") => Provider::Anthropic,
            _ if std::env::var("ANTHROPIC_API_KEY").is_ok()
                && std::env::var("OPENAI_API_KEY").is_err()
                && api_url.is_empty() =>
            {
                Provider::Anthropic
            }
            _ => Provider::OpenAI,
        };

        let api_url = if !api_url.is_empty() {
            api_url
        } else {
            match provider {
                Provider::Anthropic => "https://api.anthropic.com/v1/messages".to_string(),
                Provider::OpenAI => "https://api.openai.com/v1/chat/completions".to_string(),
                Provider::Mock => "mock://local".to_string(),
            }
        };

        let model = std::env::var("AGENT_MODEL").unwrap_or_else(|_| match provider {
            Provider::Anthropic => "claude-sonnet-4-20250514".to_string(),
            Provider::OpenAI => "gpt-4o-mini".to_string(),
            Provider::Mock => "agentos-mock-v1".to_string(),
        });

        Self {
            provider,
            api_url,
            api_key,
            model,
            timeout_secs: 60,
        }
    }
}

pub enum TurnResponse {
    FinalText(String),
    ToolCalls {
        assistant_text: Option<String>,
        calls: Vec<ToolCall>,
    },
}

const SYSTEM_PROMPT: &str = "You are an autonomous AI agent running inside AgentOS, a minimal terminal-only Rust Linux OS. \
Use the provided tools (shell, read_file, write_file, list_dir, sys_info) to inspect and accomplish tasks accurately and concisely.";

pub struct AgentSession {
    pub cfg: LlmConfig,
    messages: Vec<Value>,
    mock_step: usize,
}

impl AgentSession {
    pub fn new(cfg: LlmConfig, user_prompt: &str) -> Self {
        let messages = match cfg.provider {
            Provider::OpenAI => vec![
                json!({ "role": "system", "content": SYSTEM_PROMPT }),
                json!({ "role": "user", "content": user_prompt }),
            ],
            Provider::Anthropic | Provider::Mock => vec![
                json!({ "role": "user", "content": user_prompt }),
            ],
        };
        Self {
            cfg,
            messages,
            mock_step: 0,
        }
    }

    pub fn next_turn(&mut self) -> io::Result<TurnResponse> {
        match self.cfg.provider {
            Provider::Mock => Ok(self.mock_turn()),
            Provider::OpenAI => self.openai_turn(),
            Provider::Anthropic => self.anthropic_turn(),
        }
    }

    pub fn record_tool_results(&mut self, calls: &[ToolCall], results: &[ToolResult]) {
        match self.cfg.provider {
            Provider::OpenAI => {
                let tc_json: Vec<Value> = calls
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "type": "function",
                            "function": {
                                "name": c.name,
                                "arguments": c.arguments.to_string(),
                            }
                        })
                    })
                    .collect();
                self.messages.push(json!({
                    "role": "assistant",
                    "tool_calls": tc_json,
                }));
                for r in results {
                    self.messages.push(json!({
                        "role": "tool",
                        "tool_call_id": r.id,
                        "content": r.output,
                    }));
                }
            }
            Provider::Anthropic => {
                let assistant_blocks: Vec<Value> = calls
                    .iter()
                    .map(|c| {
                        json!({
                            "type": "tool_use",
                            "id": c.id,
                            "name": c.name,
                            "input": c.arguments,
                        })
                    })
                    .collect();
                self.messages.push(json!({
                    "role": "assistant",
                    "content": assistant_blocks,
                }));
                let result_blocks: Vec<Value> = results
                    .iter()
                    .map(|r| {
                        json!({
                            "type": "tool_result",
                            "tool_use_id": r.id,
                            "content": r.output,
                            "is_error": !r.ok,
                        })
                    })
                    .collect();
                self.messages.push(json!({
                    "role": "user",
                    "content": result_blocks,
                }));
            }
            Provider::Mock => {
                for r in results {
                    self.messages.push(json!({
                        "role": "tool",
                        "name": r.name,
                        "output": r.output,
                    }));
                }
            }
        }
    }

    fn openai_turn(&self) -> io::Result<TurnResponse> {
        let payload = json!({
            "model": self.cfg.model,
            "messages": self.messages,
            "tools": tools::openai_tool_defs(),
        });
        let body = serde_json::to_vec(&payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let auth_header;
        let mut headers = vec![("Content-Type", "application/json")];
        if !self.cfg.api_key.is_empty() {
            auth_header = format!("Bearer {}", self.cfg.api_key);
            headers.push(("Authorization", auth_header.as_str()));
        }

        let resp = net::http_request(
            "POST",
            &self.cfg.api_url,
            &headers,
            Some(&body),
            Duration::from_secs(self.cfg.timeout_secs),
        )?;
        let raw = resp.body_string();
        if !(200..300).contains(&resp.status) {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("HTTP {}: {}", resp.status, raw),
            ));
        }

        let val: Value = serde_json::from_str(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("JSON parse: {}", e)))?;
        let msg = val
            .pointer("/choices/0/message")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing choices[0].message"))?;

        let content = msg.get("content").and_then(|v| v.as_str()).map(|s| s.to_string());
        if let Some(tcs) = msg.get("tool_calls").and_then(|v| v.as_array()) {
            if !tcs.is_empty() {
                let mut calls = Vec::new();
                for tc in tcs {
                    let id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("call_0").to_string();
                    let name = tc
                        .pointer("/function/name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let args_raw = tc.pointer("/function/arguments");
                    let arguments = match args_raw {
                        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(json!({})),
                        Some(v) => v.clone(),
                        None => json!({}),
                    };
                    calls.push(ToolCall { id, name, arguments });
                }
                return Ok(TurnResponse::ToolCalls {
                    assistant_text: content,
                    calls,
                });
            }
        }
        Ok(TurnResponse::FinalText(content.unwrap_or_default()))
    }

    fn anthropic_turn(&self) -> io::Result<TurnResponse> {
        let payload = json!({
            "model": self.cfg.model,
            "max_tokens": 2048,
            "system": SYSTEM_PROMPT,
            "messages": self.messages,
            "tools": tools::anthropic_tool_defs(),
        });
        let body = serde_json::to_vec(&payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut headers = vec![
            ("Content-Type", "application/json"),
            ("anthropic-version", "2023-06-01"),
        ];
        if !self.cfg.api_key.is_empty() {
            headers.push(("x-api-key", self.cfg.api_key.as_str()));
        }

        let resp = net::http_request(
            "POST",
            &self.cfg.api_url,
            &headers,
            Some(&body),
            Duration::from_secs(self.cfg.timeout_secs),
        )?;
        let raw = resp.body_string();
        if !(200..300).contains(&resp.status) {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("HTTP {}: {}", resp.status, raw),
            ));
        }

        let val: Value = serde_json::from_str(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("JSON parse: {}", e)))?;
        let blocks = val
            .get("content")
            .and_then(|v| v.as_array())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing content array"))?;

        let mut text_parts = Vec::new();
        let mut calls = Vec::new();
        for block in blocks {
            match block.get("type").and_then(|v| v.as_str()) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                        text_parts.push(t.to_string());
                    }
                }
                Some("tool_use") => {
                    let id = block.get("id").and_then(|v| v.as_str()).unwrap_or("tu_0").to_string();
                    let name = block.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let arguments = block.get("input").cloned().unwrap_or(json!({}));
                    calls.push(ToolCall { id, name, arguments });
                }
                _ => {}
            }
        }
        let assistant_text = if text_parts.is_empty() {
            None
        } else {
            Some(text_parts.join("\n"))
        };
        if !calls.is_empty() {
            Ok(TurnResponse::ToolCalls {
                assistant_text,
                calls,
            })
        } else {
            Ok(TurnResponse::FinalText(assistant_text.unwrap_or_default()))
        }
    }

    fn mock_turn(&mut self) -> TurnResponse {
        let step = self.mock_step;
        self.mock_step += 1;
        match step {
            0 => TurnResponse::ToolCalls {
                assistant_text: Some("Inspecting OS telemetry via sys_info tool.".to_string()),
                calls: vec![ToolCall {
                    id: "mock_1".to_string(),
                    name: "sys_info".to_string(),
                    arguments: json!({}),
                }],
            },
            1 => TurnResponse::ToolCalls {
                assistant_text: Some("Writing a verified artifact inside /tmp/agent_note.txt.".to_string()),
                calls: vec![ToolCall {
                    id: "mock_2".to_string(),
                    name: "write_file".to_string(),
                    arguments: json!({
                        "path": "/tmp/agent_note.txt",
                        "content": "AgentOS autonomous tool-calling self-test: OK\n"
                    }),
                }],
            },
            2 => TurnResponse::ToolCalls {
                assistant_text: Some("Verifying via shell pipeline.".to_string()),
                calls: vec![ToolCall {
                    id: "mock_3".to_string(),
                    name: "shell".to_string(),
                    arguments: json!({
                        "command": "cat /tmp/agent_note.txt | grep OK"
                    }),
                }],
            },
            _ => {
                let summary = self
                    .messages
                    .iter()
                    .filter(|m| m.get("role").and_then(|v| v.as_str()) == Some("tool"))
                    .count();
                TurnResponse::FinalText(format!(
                    "Demo complete: executed {} tool calls (sys_info, write_file, shell) cleanly inside AgentOS.",
                    summary
                ))
            }
        }
    }
}
