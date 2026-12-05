//! Check the fixed recovery prompt's reply on both sides of the relay.

use crate::ids::Wire;
use serde_json::Value;

pub const PROMPT: &str = "Reply with exactly one word: OK";
pub const OUTPUT_LIMIT: i64 = 256;
pub const MAX_REPLY_BYTES: usize = 256 * 1024;

pub fn healthy(wire: Wire, body: &[u8], streamed: bool) -> bool {
    if body.len() > MAX_REPLY_BYTES {
        return false;
    }
    let mut text = String::new();
    if streamed {
        let mut event = "";
        let mut finished = false;
        let Ok(body) = std::str::from_utf8(body) else {
            return false;
        };
        for line in body.lines() {
            if let Some(name) = line.strip_prefix("event:") {
                event = name.trim();
            } else if line.is_empty() {
                event = "";
            } else if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if data == "[DONE]" {
                    finished = true;
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Value>(data) else {
                    return false;
                };
                if crate::upstream_error::stream_failure(&value, event).is_some() {
                    return false;
                }
                let kind = value["type"].as_str().unwrap_or(event);
                let pointer = match wire {
                    Wire::Openai => {
                        finished |= value["choices"][0]["finish_reason"].is_string();
                        "/choices/0/delta/content"
                    }
                    Wire::Responses => {
                        finished |= kind == "response.completed";
                        if kind != "response.output_text.delta" {
                            continue;
                        }
                        "/delta"
                    }
                    Wire::Claude => {
                        finished |= kind == "message_stop";
                        if kind != "content_block_delta" {
                            continue;
                        }
                        "/delta/text"
                    }
                    Wire::Gemini => {
                        finished |= value["candidates"][0]["finishReason"] == "STOP";
                        append_gemini(&value, &mut text);
                        continue;
                    }
                };
                text.push_str(value.pointer(pointer).and_then(Value::as_str).unwrap_or(""));
            }
        }
        if !finished {
            return false;
        }
    } else {
        let Ok(value) = serde_json::from_slice::<Value>(body) else {
            return false;
        };
        if value.get("error").is_some_and(|e| !e.is_null()) || value["status"] == "failed" {
            return false;
        }
        match wire {
            Wire::Openai => text.push_str(
                value["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap_or(""),
            ),
            Wire::Claude => append_text(&value["content"], &mut text),
            Wire::Gemini => append_gemini(&value, &mut text),
            Wire::Responses => {
                for message in value["output"].as_array().into_iter().flatten() {
                    if message["type"] == "message" {
                        append_text(&message["content"], &mut text);
                    }
                }
            }
        }
    }
    text.trim().trim_end_matches('.').eq_ignore_ascii_case("OK")
}

fn append_text(parts: &Value, text: &mut String) {
    for part in parts.as_array().into_iter().flatten() {
        if matches!(part["type"].as_str(), Some("text" | "output_text")) {
            text.push_str(part["text"].as_str().unwrap_or(""));
        }
    }
}

fn append_gemini(value: &Value, text: &mut String) {
    let value = value.get("response").unwrap_or(value);
    for part in value["candidates"][0]["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if part["thought"] != true {
            text.push_str(part["text"].as_str().unwrap_or(""));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_real_reply_and_a_complete_stream() {
        assert!(healthy(
            Wire::Openai,
            br#"{"choices":[{"message":{"content":"OK"}}]}"#,
            false
        ));
        assert!(!healthy(
            Wire::Openai,
            br#"{"error":{"message":"OK"}}"#,
            false
        ));
        let delta = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"OK\"}\n\n";
        assert!(!healthy(Wire::Responses, delta.as_bytes(), true));
        assert!(healthy(
            Wire::Responses,
            format!("{delta}data: {{\"type\":\"response.completed\"}}\n\n").as_bytes(),
            true
        ));
        assert!(!healthy(
            Wire::Responses,
            format!("{delta}data: {{\"type\":\"response.failed\"}}\n\n").as_bytes(),
            true
        ));
    }
}
