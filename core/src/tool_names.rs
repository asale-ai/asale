//! Putting a caller's own tool names back into a Claude answer.
//!
//! On a subscription lane the fingerprint module sends a third-party caller's
//! tools under MCP-style aliases (see [`crate::cloak::CloakResult::tool_names`]):
//! a `tools` list Claude Code itself would never send is part of what Anthropic
//! bills to extra usage. The model answers with the alias, which the caller has
//! never heard of, so every `tool_use` block in the answer is renamed back
//! before it leaves this seller — in a buffered body, and in a stream's
//! `content_block_start` frames (the only Messages frame that carries a name).

use std::collections::HashMap;

/// Alias → original name.
#[derive(Debug, Clone, Default)]
pub struct ToolNames(HashMap<String, String>);

impl ToolNames {
    pub fn new(pairs: Vec<(String, String)>) -> Self {
        Self(pairs.into_iter().collect())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// A buffered Messages body with the original names back, or the body as
    /// it came when there is nothing to rename or it is not JSON.
    pub fn restore_body(&self, body: Vec<u8>) -> Vec<u8> {
        if self.is_empty() {
            return body;
        }
        let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&body) else { return body };
        let mut changed = false;
        if let Some(blocks) = v.get_mut("content").and_then(|c| c.as_array_mut()) {
            for b in blocks {
                changed |= self.restore_block(b);
            }
        }
        if !changed {
            return body;
        }
        serde_json::to_vec(&v).unwrap_or(body)
    }

    fn restore_block(&self, b: &mut serde_json::Value) -> bool {
        let is_use = b.get("type").and_then(|t| t.as_str()).is_some_and(|t| t == "tool_use" || t == "server_tool_use");
        if !is_use {
            return false;
        }
        let Some(original) = b.get("name").and_then(|n| n.as_str()).and_then(|n| self.0.get(n)).cloned() else {
            return false;
        };
        if let Some(o) = b.as_object_mut() {
            o.insert("name".into(), serde_json::Value::String(original));
        }
        true
    }

    /// One SSE line with the original name back, if it is a
    /// `content_block_start` for a renamed tool.
    fn restore_line(&self, line: &[u8]) -> Option<Vec<u8>> {
        let rest = line.strip_prefix(b"data:")?;
        let (json, eol) = match rest.iter().rposition(|&c| c != b'\n' && c != b'\r') {
            Some(end) => rest.split_at(end + 1),
            None => return None,
        };
        // Cheap test before parsing every frame of every answer.
        if !json.windows(19).any(|w| w == b"content_block_start") {
            return None;
        }
        let mut v: serde_json::Value = serde_json::from_slice(json).ok()?;
        if v.get("type").and_then(|t| t.as_str()) != Some("content_block_start") {
            return None;
        }
        if !self.restore_block(v.get_mut("content_block")?) {
            return None;
        }
        let mut out = b"data: ".to_vec();
        out.extend_from_slice(&serde_json::to_vec(&v).ok()?);
        out.extend_from_slice(eol);
        Some(out)
    }
}

/// Renames tools in a Messages SSE stream as it passes, a line at a time. A
/// line a chunk boundary cut in half is held until the rest of it arrives.
#[derive(Debug, Default)]
pub struct StreamRestorer {
    names: ToolNames,
    held: Vec<u8>,
}

impl StreamRestorer {
    pub fn new(names: ToolNames) -> Self {
        Self { names, held: Vec::new() }
    }

    /// The part of the stream that can go out now. With nothing to rename,
    /// the chunk itself.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        if self.names.is_empty() {
            return chunk.to_vec();
        }
        self.held.extend_from_slice(chunk);
        let Some(last_nl) = self.held.iter().rposition(|&c| c == b'\n') else { return Vec::new() };
        let ready: Vec<u8> = self.held.drain(..=last_nl).collect();
        let mut out = Vec::with_capacity(ready.len());
        for line in ready.split_inclusive(|&c| c == b'\n') {
            match self.names.restore_line(line) {
                Some(l) => out.extend_from_slice(&l),
                None => out.extend_from_slice(line),
            }
        }
        out
    }

    /// Whatever is left once the stream has ended.
    pub fn finish(&mut self) -> Vec<u8> {
        let rest = std::mem::take(&mut self.held);
        self.names.restore_line(&rest).unwrap_or(rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> ToolNames {
        ToolNames::new(vec![("mcp__oak_reef__plum_read".into(), "read".into())])
    }

    #[test]
    fn buffered_body_gets_original_names() {
        let body = br#"{"content":[{"type":"text","text":"x"},{"type":"tool_use","id":"a","name":"mcp__oak_reef__plum_read","input":{}},{"type":"tool_use","id":"b","name":"other","input":{}}]}"#;
        let v: serde_json::Value = serde_json::from_slice(&names().restore_body(body.to_vec())).unwrap();
        assert_eq!(v["content"][1]["name"], "read");
        assert_eq!(v["content"][2]["name"], "other");
        // Untouched bodies come back byte for byte.
        let plain = br#"{"content":[{"type":"text","text":"x"}]}"#.to_vec();
        assert_eq!(names().restore_body(plain.clone()), plain);
        assert_eq!(ToolNames::default().restore_body(body.to_vec()), body.to_vec());
    }

    #[test]
    fn stream_frames_split_across_chunks_are_renamed() {
        let frame = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"a\",\"name\":\"mcp__oak_reef__plum_read\",\"input\":{}}}\n\nevent: ping\ndata: {\"type\":\"ping\"}\n\n";
        let mut r = StreamRestorer::new(names());
        let mut out = Vec::new();
        for piece in frame.as_bytes().chunks(7) {
            out.extend(r.push(piece));
        }
        out.extend(r.finish());
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("\"name\":\"read\""), "{text}");
        assert!(!text.contains("mcp__"));
        assert!(text.ends_with("data: {\"type\":\"ping\"}\n\n"));
        assert!(text.starts_with("event: content_block_start\ndata: {"));
    }

    #[test]
    fn stream_without_names_passes_through() {
        let mut r = StreamRestorer::new(ToolNames::default());
        assert_eq!(r.push(b"data: {\"a\":1"), b"data: {\"a\":1".to_vec());
        assert!(r.finish().is_empty());
    }

    #[test]
    fn unterminated_last_line_is_flushed() {
        let mut r = StreamRestorer::new(names());
        assert!(r.push(b"data: {\"type\":\"message_stop\"}").is_empty());
        assert_eq!(r.finish(), b"data: {\"type\":\"message_stop\"}".to_vec());
    }
}
