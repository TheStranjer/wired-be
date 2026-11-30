//! Reading the file name out of a `Content-Disposition` value.

/// The longest file name kept.
const MAX_NAME_LEN: usize = 255;

/// Decodes the `%XX` escapes of `text`; bytes that are not valid UTF-8 become `U+FFFD`.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        let escaped = if byte == b'%' {
            bytes
                .get(index + 1..index + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        } else {
            None
        };
        if let Some(value) = escaped {
            out.push(value);
            index += 3;
        } else {
            out.push(byte);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The file name a `Content-Disposition` value gives, if it gives a usable one.
///
/// The RFC 5987 `filename*=utf-8''…` form wins over `filename=`. A name that
/// is empty, too long or has a control character is not usable.
pub(super) fn filename_of(disposition: &str) -> Option<String> {
    let params: Vec<(String, &str)> = disposition
        .split(';')
        .skip(1)
        .filter_map(|piece| piece.split_once('='))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim()))
        .collect();
    let extended = params
        .iter()
        .find(|(name, _)| name == "filename*")
        .and_then(|(_, value)| value.split_once("''"))
        .map(|(_, encoded)| percent_decode(encoded));
    let plain = params
        .iter()
        .find(|(name, _)| name == "filename")
        .map(|(_, value)| value.trim_matches('"').to_owned());
    extended
        .or(plain)
        .filter(|name| !name.is_empty() && name.len() <= MAX_NAME_LEN)
        .filter(|name| !name.chars().any(char::is_control))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plain, quoted and bare names are read.
    #[test]
    fn plain_names_are_read() {
        assert_eq!(
            filename_of("attachment; filename=\"cat.png\"").as_deref(),
            Some("cat.png"),
            "quoted"
        );
        assert_eq!(
            filename_of("inline; filename=cat.png").as_deref(),
            Some("cat.png"),
            "bare"
        );
    }

    /// The extended form is percent-decoded and wins over the plain one.
    #[test]
    fn the_extended_form_wins() {
        assert_eq!(
            filename_of("attachment; filename=\"x.png\"; filename*=utf-8''caf%C3%A9.png")
                .as_deref(),
            Some("café.png"),
            "decoded"
        );
    }

    /// No name, an empty one, or one with a control character is nothing.
    #[test]
    fn unusable_names_are_none() {
        assert_eq!(filename_of("inline"), None, "no name");
        assert_eq!(filename_of("inline; filename=\"\""), None, "empty");
        assert_eq!(
            filename_of("inline; filename*=utf-8''a%0Ab"),
            None,
            "a line break"
        );
        assert_eq!(
            filename_of(&format!("inline; filename={}", "a".repeat(300))),
            None,
            "too long"
        );
    }

    /// A broken escape is kept as it is.
    #[test]
    fn a_broken_escape_is_kept() {
        assert_eq!(
            filename_of("inline; filename*=utf-8''100%").as_deref(),
            Some("100%"),
            "a lone percent sign"
        );
    }
}
