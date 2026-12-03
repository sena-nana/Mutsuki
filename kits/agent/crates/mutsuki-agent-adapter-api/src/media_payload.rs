use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

use mutsuki_agent_contracts::{ProtocolError, ProtocolErrorClass, ResourceAccess, ResourceRef};

/// Maximum inline payload size (20 MiB) read from a file-backed media resource.
pub const MAX_INLINE_MEDIA_BYTES: usize = 20 * 1024 * 1024;

/// Maximum inline UTF-8 text document size (128 KiB) expanded directly into prompt text.
pub const MAX_INLINE_TEXT_DOCUMENT_BYTES: usize = 128 * 1024;

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes `input` using standard RFC 4648 base64 with `=` padding.
pub fn encode_base64(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, remainder) = input.as_chunks::<3>();
    for &[b0, b1, b2] in chunks {
        let b0 = usize::from(b0);
        let b1 = usize::from(b1);
        let b2 = usize::from(b2);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(BASE64_ALPHABET[(triple >> 18) & 0x3f]));
        out.push(char::from(BASE64_ALPHABET[(triple >> 12) & 0x3f]));
        out.push(char::from(BASE64_ALPHABET[(triple >> 6) & 0x3f]));
        out.push(char::from(BASE64_ALPHABET[triple & 0x3f]));
    }
    match remainder {
        [b0] => {
            let b0 = usize::from(*b0);
            out.push(char::from(BASE64_ALPHABET[b0 >> 2]));
            out.push(char::from(BASE64_ALPHABET[(b0 & 0x03) << 4]));
            out.push('=');
            out.push('=');
        }
        [b0, b1] => {
            let b0 = usize::from(*b0);
            let b1 = usize::from(*b1);
            let pair = (b0 << 8) | b1;
            out.push(char::from(BASE64_ALPHABET[(pair >> 10) & 0x3f]));
            out.push(char::from(BASE64_ALPHABET[(pair >> 4) & 0x3f]));
            out.push(char::from(BASE64_ALPHABET[(pair & 0x0f) << 2]));
            out.push('=');
        }
        _ => {}
    }
    out
}

/// Reads up to `max_bytes` from a file-backed `ResourceRef`.
///
/// Returns `Ok(None)` when `resource.access` is not `ResourceAccess::MmapFile`.
pub fn read_resource_bytes(
    resource: &ResourceRef,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, ProtocolError> {
    let ResourceAccess::MmapFile {
        path, offset, len, ..
    } = &resource.access
    else {
        return Ok(None);
    };

    let mut file = File::open(path).map_err(|err| {
        media_error(
            "agent.adapter.media_read_failed",
            format!("failed to open media resource `{path}`: {err}"),
        )
    })?;

    if *offset > 0 {
        file.seek(SeekFrom::Start(*offset)).map_err(|err| {
            media_error(
                "agent.adapter.media_read_failed",
                format!("failed to seek media resource `{path}`: {err}"),
            )
        })?;
    }

    let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if *len > 0 {
        if *len > max_bytes_u64 {
            return Err(media_error(
                "agent.adapter.media_too_large",
                format!(
                    "media resource `{path}` size {len} bytes exceeds limit of {max_bytes} bytes"
                ),
            ));
        }
        let target_len = usize::try_from(*len).map_err(|_| {
            media_error(
                "agent.adapter.media_too_large",
                format!("media resource `{path}` size exceeds addressable memory"),
            )
        })?;
        let mut buf = vec![0_u8; target_len];
        file.read_exact(&mut buf).map_err(|err| {
            media_error(
                "agent.adapter.media_read_failed",
                format!("failed to read media resource `{path}`: {err}"),
            )
        })?;
        return Ok(Some(buf));
    }

    let take_limit = max_bytes_u64.saturating_add(1);
    let mut buf = Vec::new();
    file.take(take_limit).read_to_end(&mut buf).map_err(|err| {
        media_error(
            "agent.adapter.media_read_failed",
            format!("failed to read media resource `{path}`: {err}"),
        )
    })?;
    if buf.len() > max_bytes {
        return Err(media_error(
            "agent.adapter.media_too_large",
            format!("media resource `{path}` exceeds limit of {max_bytes} bytes"),
        ));
    }
    Ok(Some(buf))
}

/// Encodes a file-backed image or binary resource as a `data:<mime_type>;base64,...` URI.
///
/// Returns `Ok(None)` when `resource.access` is not `ResourceAccess::MmapFile`.
pub fn image_data_uri(
    resource: &ResourceRef,
    mime_type: &str,
    max_bytes: usize,
) -> Result<Option<String>, ProtocolError> {
    let Some(bytes) = read_resource_bytes(resource, max_bytes)? else {
        return Ok(None);
    };
    let encoded = encode_base64(&bytes);
    Ok(Some(format!("data:{mime_type};base64,{encoded}")))
}

/// Returns `true` when `mime_type` represents UTF-8 textual content suitable for inline prompt text.
pub fn is_text_document_mime(mime_type: &str) -> bool {
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or(mime_type)
        .trim()
        .to_ascii_lowercase();
    base.starts_with("text/")
        || matches!(
            base.as_str(),
            "application/json"
                | "application/xml"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/javascript"
                | "application/typescript"
                | "application/sql"
        )
        || base.ends_with("+json")
        || base.ends_with("+xml")
}

/// Reads and validates a file-backed UTF-8 text document up to `max_bytes`.
///
/// Returns `Ok(None)` when `resource.access` is not `ResourceAccess::MmapFile`.
pub fn decode_utf8_document_text(
    resource: &ResourceRef,
    max_bytes: usize,
) -> Result<Option<String>, ProtocolError> {
    let Some(bytes) = read_resource_bytes(resource, max_bytes)? else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes).map_err(|err| {
        media_error(
            "agent.adapter.invalid_document_encoding",
            format!(
                "text document `{}` is not valid UTF-8: {err}",
                resource.ref_id.as_str()
            ),
        )
    })?;
    Ok(Some(text))
}

fn media_error(code: &'static str, message: String) -> ProtocolError {
    ProtocolError {
        code: code.into(),
        class: ProtocolErrorClass::NonRetryable,
        message,
        retry_after_ms: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempFile {
        path: PathBuf,
    }

    impl TempFile {
        fn write(bytes: &[u8]) -> Self {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "mutsuki-adapter-api-media-{}-{id}.bin",
                std::process::id()
            ));
            std::fs::write(&path, bytes).expect("write temp file");
            Self { path }
        }

        fn path_string(&self) -> String {
            self.path.to_string_lossy().into_owned()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn mmap_resource(path: &str, offset: u64, len: u64) -> ResourceRef {
        serde_json::from_value(json!({
            "ref_id": "res-1",
            "resource_id": {
                "kind_id": "attachment",
                "slot_id": "slot-1",
                "generation": 1,
                "version": 1
            },
            "semantic": "frozen_value",
            "provider_id": "fs",
            "resource_kind": "attachment",
            "schema": "bytes",
            "version": 1,
            "generation": 1,
            "access": {
                "type": "mmap_file",
                "path": path,
                "offset": offset,
                "len": len,
                "readonly": true
            },
            "size_hint": null,
            "content_hash": null,
            "lifetime": "persistent",
            "lease": null,
            "seal_state": "sealed"
        }))
        .expect("build mmap ResourceRef")
    }

    fn stream_resource() -> ResourceRef {
        serde_json::from_value(json!({
            "ref_id": "stream-1",
            "resource_id": {
                "kind_id": "attachment",
                "slot_id": "slot-2",
                "generation": 1,
                "version": 1
            },
            "semantic": "stream_resource",
            "provider_id": "stream",
            "resource_kind": "attachment",
            "schema": "bytes",
            "version": 1,
            "generation": 1,
            "access": {
                "type": "stream",
                "endpoint": "memory://stream-1"
            },
            "size_hint": null,
            "content_hash": null,
            "lifetime": "persistent",
            "lease": null,
            "seal_state": "sealed"
        }))
        .expect("build stream ResourceRef")
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foob"), "Zm9vYg==");
        assert_eq!(encode_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn reads_mmap_file_full_slice_and_rejects_oversize() {
        let temp = TempFile::write(b"hello world!");
        let full = mmap_resource(&temp.path_string(), 0, 0);
        assert_eq!(
            read_resource_bytes(&full, 64).unwrap(),
            Some(b"hello world!".to_vec())
        );

        let sliced = mmap_resource(&temp.path_string(), 6, 5);
        assert_eq!(
            read_resource_bytes(&sliced, 64).unwrap(),
            Some(b"world".to_vec())
        );

        let uri = image_data_uri(&sliced, "image/png", 64).unwrap();
        assert_eq!(uri.as_deref(), Some("data:image/png;base64,d29ybGQ="));

        let err = read_resource_bytes(&full, 4).unwrap_err();
        assert_eq!(err.code, "agent.adapter.media_too_large");

        assert_eq!(read_resource_bytes(&stream_resource(), 64).unwrap(), None);
    }

    #[test]
    fn detects_text_document_mimes_and_decodes_utf8() {
        assert!(is_text_document_mime("text/plain; charset=utf-8"));
        assert!(is_text_document_mime("application/json"));
        assert!(is_text_document_mime("application/problem+json"));
        assert!(!is_text_document_mime("application/pdf"));
        assert!(!is_text_document_mime("image/png"));

        let temp = TempFile::write("{\"ok\":true}".as_bytes());
        let res = mmap_resource(&temp.path_string(), 0, 0);
        assert_eq!(
            decode_utf8_document_text(&res, 64).unwrap().as_deref(),
            Some("{\"ok\":true}")
        );
    }
}
