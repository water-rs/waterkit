//! Windows `CF_HTML` ("HTML Format") header encoding and decoding.
//!
//! Specification:
//! <https://learn.microsoft.com/en-us/windows/win32/dataxchg/html-clipboard-format>

use crate::error::ClipboardError;

const START_FRAGMENT_MARKER: &str = "<!--StartFragment-->";
const END_FRAGMENT_MARKER: &str = "<!--EndFragment-->";
const HTML_PREFIX: &str = "<html>\r\n<body>\r\n<!--StartFragment-->";
const HTML_SUFFIX: &str = "<!--EndFragment-->\r\n</body>\r\n</html>";

/// Byte length of the fixed-width 10-digit `CF_HTML` 0.9 header:
/// `Version:0.9\r\n` (13) plus `StartHTML` (22), `EndHTML` (20),
/// `StartFragment` (26), and `EndFragment` (24) = 105 bytes.
const HEADER_LEN: usize = 105;

/// Encode an HTML fragment into a NUL-terminated `CF_HTML` UTF-8 buffer.
#[cfg(any(target_os = "windows", test))]
pub fn encode_cf_html(html: &str) -> Vec<u8> {
    let start_html = HEADER_LEN;
    let start_fragment = start_html + HTML_PREFIX.len();
    let end_fragment = start_fragment + html.len();
    let end_html = end_fragment + HTML_SUFFIX.len();

    let header = format!(
        "Version:0.9\r\n\
         StartHTML:{start_html:010}\r\n\
         EndHTML:{end_html:010}\r\n\
         StartFragment:{start_fragment:010}\r\n\
         EndFragment:{end_fragment:010}\r\n"
    );
    debug_assert_eq!(header.len(), HEADER_LEN);

    let mut out = Vec::with_capacity(end_html + 1);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(HTML_PREFIX.as_bytes());
    out.extend_from_slice(html.as_bytes());
    out.extend_from_slice(HTML_SUFFIX.as_bytes());
    out.push(0);
    out
}

/// Decode a `CF_HTML` buffer back into its HTML fragment.
///
/// Follows `StartFragment`/`EndFragment` byte offsets first, falling back to
/// `StartHTML`/`EndHTML`, then `<!--StartFragment-->`/`<!--EndFragment-->`
/// markers, and finally raw UTF-8 when no `CF_HTML` header is present.
#[cfg(any(target_os = "windows", test))]
pub fn decode_cf_html(raw: &[u8]) -> Result<String, ClipboardError> {
    let bytes = raw
        .iter()
        .position(|&b| b == 0)
        .map_or(raw, |pos| &raw[..pos]);

    let offsets = parse_offsets(bytes);

    if let (Some(start), Some(end)) = (offsets.start_fragment, offsets.end_fragment)
        && start <= end
        && end <= bytes.len()
    {
        return String::from_utf8(bytes[start..end].to_vec()).map_err(|error| {
            ClipboardError::Decode(format!("CF_HTML fragment is not valid UTF-8: {error}"))
        });
    }

    if let (Some(start), Some(end)) = (offsets.start_html, offsets.end_html)
        && start <= end
        && end <= bytes.len()
    {
        let doc = String::from_utf8(bytes[start..end].to_vec()).map_err(|error| {
            ClipboardError::Decode(format!("CF_HTML document is not valid UTF-8: {error}"))
        })?;
        if let Some(fragment) = extract_markers(&doc) {
            return Ok(fragment.to_owned());
        }
        return Ok(doc);
    }

    let full = String::from_utf8(bytes.to_vec())
        .map_err(|error| ClipboardError::Decode(format!("CF_HTML is not valid UTF-8: {error}")))?;
    if let Some(fragment) = extract_markers(&full) {
        return Ok(fragment.to_owned());
    }
    Ok(full)
}

#[derive(Default)]
struct CfHtmlOffsets {
    start_html: Option<usize>,
    end_html: Option<usize>,
    start_fragment: Option<usize>,
    end_fragment: Option<usize>,
}

fn parse_offsets(bytes: &[u8]) -> CfHtmlOffsets {
    let mut offsets = CfHtmlOffsets::default();
    let header_end = bytes.iter().position(|&b| b == b'<').unwrap_or(bytes.len());
    let Ok(header) = std::str::from_utf8(&bytes[..header_end]) else {
        return offsets;
    };

    for line in header.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let Some(parsed) = parse_non_negative_offset(value) else {
            continue;
        };
        if key.eq_ignore_ascii_case("StartHTML") {
            offsets.start_html = Some(parsed);
        } else if key.eq_ignore_ascii_case("EndHTML") {
            offsets.end_html = Some(parsed);
        } else if key.eq_ignore_ascii_case("StartFragment") {
            offsets.start_fragment = Some(parsed);
        } else if key.eq_ignore_ascii_case("EndFragment") {
            offsets.end_fragment = Some(parsed);
        }
    }
    offsets
}

fn parse_non_negative_offset(value: &str) -> Option<usize> {
    let trimmed = value.trim();
    if trimmed.starts_with('-') {
        return None;
    }
    trimmed.parse::<usize>().ok()
}

fn extract_markers(html: &str) -> Option<&str> {
    let start_idx = html.find(START_FRAGMENT_MARKER)? + START_FRAGMENT_MARKER.len();
    let rest = &html[start_idx..];
    let end_rel = rest.find(END_FRAGMENT_MARKER)?;
    Some(&rest[..end_rel])
}

#[cfg(test)]
mod tests {
    use super::{decode_cf_html, encode_cf_html};

    #[test]
    fn round_trips_ascii_and_cjk_html() {
        for sample in [
            "<b>waterkit</b> owned",
            "<p>中文 / 日本語 / 한국어 🎉</p>",
            "",
        ] {
            let encoded = encode_cf_html(sample);
            assert_eq!(encoded.last(), Some(&0));
            let decoded = decode_cf_html(&encoded).unwrap();
            assert_eq!(decoded, sample);
        }
    }

    #[test]
    fn decodes_chrome_style_lf_headers_with_negative_start_html() {
        let payload = b"Version:0.9\nStartHTML:-1\nEndHTML:-1\nStartFragment:0000000084\nEndFragment:0000000097\n<b>hello</b>!\0";
        assert_eq!(decode_cf_html(payload).unwrap(), "<b>hello</b>!");
    }

    #[test]
    fn falls_back_to_markers_when_offsets_are_missing() {
        let payload = b"<html><body><!--StartFragment--><i>hi</i><!--EndFragment--></body></html>";
        assert_eq!(decode_cf_html(payload).unwrap(), "<i>hi</i>");
    }

    #[test]
    fn passes_raw_html_without_header_verbatim() {
        let payload = b"<div>plain html</div>\0";
        assert_eq!(decode_cf_html(payload).unwrap(), "<div>plain html</div>");
    }
}
