//! One bounded zstd frame per request. Compress the final serialized bytes only:
//! signatures, task accounting and retries always use the original payload.
pub const CAPABILITY: &str = "x-asale-request-zstd";
pub const MIN: usize = 4096;
pub const MAX: usize = 8 * 1024 * 1024;

pub fn enabled() -> bool {
    !matches!(
        std::env::var("ASALE_REQUEST_ZSTD").as_deref(),
        Ok("0" | "false")
    )
}

/// Skip tiny, very large and poorly compressible messages.
pub fn encode(input: &[u8]) -> Option<Vec<u8>> {
    if !(MIN..=MAX).contains(&input.len()) {
        return None;
    }
    let wire = zstd::bulk::compress(input, 1).ok()?;
    (wire.len() <= input.len() * 9 / 10).then_some(wire)
}

/// Only accept our single-frame format. Check the declared length before allocating.
pub fn decode(wire: &[u8], limit: usize) -> Option<Vec<u8>> {
    let limit = limit.min(MAX);
    if wire.len() > limit || !wire.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        return None;
    }
    let size = zstd::zstd_safe::get_frame_content_size(wire).ok()??;
    if size == 0
        || size > limit as u64
        || zstd::zstd_safe::find_frame_compressed_size(wire).ok()? != wire.len()
    {
        return None;
    }
    let raw = zstd::bulk::decompress(wire, size as usize).ok()?;
    (raw.len() == size as usize).then_some(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_and_bounded() {
        let data = "工具调用 / code / 🦀".repeat(8192);
        let frame = encode(data.as_bytes()).unwrap();
        assert_eq!(decode(&frame, data.len()).unwrap(), data.as_bytes());
        assert!(decode(&frame, data.len() - 1).is_none());
        assert!(decode(&frame[..frame.len() - 1], MAX).is_none());
        assert!(decode(&frame.repeat(2), MAX).is_none());
        assert!(decode(b"plain", MAX).is_none());
        assert!(encode(&[0; MIN - 1]).is_none());
        assert!(encode(&vec![0; MAX + 1]).is_none());
    }
}
