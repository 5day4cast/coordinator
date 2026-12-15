//! Pure `application/x-www-form-urlencoded` query string encoding without HTTP/URL client deps.

/// Percent-encode one `application/x-www-form-urlencoded` component, matching WHATWG URL
/// `query_pairs_mut().append_pair(...)` byte-for-byte.
pub fn encode_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b' ' => out.push('+'),
            b'*' | b'-' | b'.' | b'_' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => {
                out.push(byte as char);
            }
            _ => {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    out
}

/// Encode `(key, value)` pairs as a query string without a leading `?`.
pub fn encode_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut out = String::new();
    for (index, (key, value)) in pairs.into_iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        out.push_str(&encode_component(key));
        out.push('=');
        out.push_str(&encode_component(value));
    }
    out
}

/// Format `path?encoded_pairs`.
pub fn url_with_pairs<'a>(
    path: &str,
    pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> String {
    let query = encode_pairs(pairs);
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_form_urlencoded_query_pairs_matching_whatwg() {
        assert_eq!(
            url_with_pairs("/admin/visitors", [("ip", "2001:db8::1")]),
            "/admin/visitors?ip=2001%3Adb8%3A%3A1"
        );
        assert_eq!(
            encode_pairs([
                ("location", "Portland & coast"),
                ("near", "KPDX"),
                ("utf8", "café"),
            ]),
            "location=Portland+%26+coast&near=KPDX&utf8=caf%C3%A9"
        );
        assert_eq!(encode_pairs([]), "");
        assert_eq!(url_with_pairs("/admin/visitors", []), "/admin/visitors");
    }
}
