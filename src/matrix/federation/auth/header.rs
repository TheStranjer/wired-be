//! Parsing of the `Authorization: X-Matrix ...` header.
//!
//! Parameter values may be quoted strings (with `\` escapes) or bare tokens;
//! parameters this server does not know are ignored, as the spec asks.

/// The scheme name, matched without regard to case.
const SCHEME: &str = "X-Matrix";

/// The parameters of an `X-Matrix` header.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct XMatrix {
    /// The server that signed the request.
    pub(super) origin: String,
    /// The server the request was signed for, when the sender says.
    pub(super) destination: Option<String>,
    /// The full id of the signing key, `ed25519:<id>`.
    pub(super) key: String,
    /// The unpadded base64 of the signature.
    pub(super) sig: String,
}

/// Reads one parameter value from `chars`: a quoted string or a bare token.
fn read_value<I>(chars: &mut std::iter::Peekable<I>) -> Option<String>
where
    I: Iterator<Item = char>,
{
    let mut value = String::new();
    if chars.peek() == Some(&'"') {
        let _opening_quote = chars.next();
        loop {
            match chars.next()? {
                '"' => break,
                '\\' => value.push(chars.next()?),
                other => value.push(other),
            }
        }
    } else {
        while let Some(next) = chars.next_if(|c| *c != ',') {
            value.push(next);
        }
        value.truncate(value.trim_end().len());
    }
    Some(value)
}

/// Reads one parameter name from `chars`, up to its `=`.
fn read_name<I>(chars: &mut std::iter::Peekable<I>) -> Option<String>
where
    I: Iterator<Item = char>,
{
    let mut name = String::new();
    while let Some(next) = chars.next_if(|c| *c != '=') {
        if next == ',' || next.is_whitespace() {
            return None;
        }
        name.push(next);
    }
    (chars.next() == Some('=') && !name.is_empty()).then_some(name)
}

/// The `name=value` pairs of `params`, names in lower case.
fn read_params(params: &str) -> Option<Vec<(String, String)>> {
    let mut chars = params.chars().peekable();
    let mut pairs = Vec::new();
    loop {
        while chars.next_if(|c| *c == ',' || c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return Some(pairs);
        }
        let name = read_name(&mut chars)?;
        let value = read_value(&mut chars)?;
        pairs.push((name.to_ascii_lowercase(), value));
    }
}

/// The value of the first parameter called `name`.
fn find(pairs: &[(String, String)], name: &str) -> Option<String> {
    pairs
        .iter()
        .find(|(candidate, _)| candidate == name)
        .map(|(_, value)| value.clone())
}

/// Parses the value of an `Authorization` header as `X-Matrix`.
///
/// # Errors
///
/// A short description when the scheme is another one, the parameters are
/// malformed, or `origin`, `key` or `sig` is missing.
pub(super) fn parse(header: &str) -> Result<XMatrix, &'static str> {
    let (scheme, params) = header
        .trim()
        .split_once(char::is_whitespace)
        .ok_or("Malformed Authorization header")?;
    if !scheme.eq_ignore_ascii_case(SCHEME) {
        return Err("Unsupported authorization scheme");
    }
    let pairs = read_params(params).ok_or("Malformed X-Matrix parameters")?;
    match (
        find(&pairs, "origin"),
        find(&pairs, "key"),
        find(&pairs, "sig"),
    ) {
        (Some(origin), Some(key), Some(sig)) => Ok(XMatrix {
            origin,
            destination: find(&pairs, "destination"),
            key,
            sig,
        }),
        _ => Err("X-Matrix header lacks origin, key or sig"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parameters every accepted variant carries.
    fn expected(destination: Option<&str>) -> XMatrix {
        XMatrix {
            origin: "remote.example".to_owned(),
            destination: destination.map(str::to_owned),
            key: "ed25519:a_key1".to_owned(),
            sig: "c2ln+/".to_owned(),
        }
    }

    /// Quoted values parse.
    #[test]
    fn quoted_values_parse() {
        let header = r#"X-Matrix origin="remote.example",destination="here.example",key="ed25519:a_key1",sig="c2ln+/""#;
        assert_eq!(parse(header), Ok(expected(Some("here.example"))), "parsed");
    }

    /// Bare values parse, with or without spaces after the commas.
    #[test]
    fn unquoted_values_parse() {
        let header = "X-Matrix origin=remote.example, destination=here.example,key=ed25519:a_key1,  sig=c2ln+/";
        assert_eq!(parse(header), Ok(expected(Some("here.example"))), "parsed");
    }

    /// Quoted and bare values may be mixed, and the scheme and names ignore case.
    #[test]
    fn mixed_values_and_case_parse() {
        let header = r#"x-matrix ORIGIN=remote.example,Key="ed25519:a_key1",sig=c2ln+/"#;
        assert_eq!(parse(header), Ok(expected(None)), "no destination");
    }

    /// Unknown parameters are skipped.
    #[test]
    fn unknown_parameters_are_ignored() {
        let header =
            r#"X-Matrix origin=remote.example,extra="a,b",key=ed25519:a_key1,sig=c2ln+/,more=1"#;
        assert_eq!(parse(header), Ok(expected(None)), "parsed");
    }

    /// A backslash escapes the next character inside quotes.
    #[test]
    fn quoted_escapes_are_resolved() {
        let header = r#"X-Matrix origin="remote\".example",key=k,sig=s"#;
        let parsed = parse(header).expect("parses");
        assert_eq!(parsed.origin, "remote\".example", "unescaped");
    }

    /// Another scheme, a missing parameter, or garbage is refused.
    #[test]
    fn malformed_headers_are_refused() {
        for header in [
            "Bearer abc",
            "X-Matrix",
            "X-Matrix origin=a,key=b",
            "X-Matrix origin=a,sig=b",
            "X-Matrix key=a,sig=b",
            "X-Matrix origin",
            "X-Matrix origin=\"unterminated,key=b,sig=c",
            "X-Matrix origin a=b",
            "X-Matrix =a,key=b,sig=c",
            "",
        ] {
            assert!(parse(header).is_err(), "{header:?} is refused");
        }
    }
}
