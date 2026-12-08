//! Flag-parsing helpers shared by the subcommand parsers.
//!
//! Each helper takes the subcommand's usage text so its error messages
//! carry the help of the command that was mistyped.

/// One argument as its flag and its `=`-attached value, if any.
pub(super) fn split_flag(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((flag, value)) => (flag, Some(value)),
        None => (arg, None),
    }
}

/// The value of one `--flag`: the text attached after `=`, or the next
/// argument when there is none attached.
pub(super) fn flag_value<'a, I>(
    attached: Option<&'a str>,
    rest: &mut I,
    flag: &str,
    usage: &str,
) -> Result<String, String>
where
    I: Iterator<Item = &'a String>,
{
    attached.map_or_else(
        || {
            rest.next()
                .cloned()
                .ok_or_else(|| format!("`{flag}` is missing its value\n\n{usage}"))
        },
        |text| Ok(text.to_owned()),
    )
}

/// Stores one flag's value in its slot, refusing a repeated flag and an
/// empty value.
pub(super) fn set_flag(
    slot: &mut Option<String>,
    value: String,
    flag: &str,
    usage: &str,
) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("`{flag}` was given twice\n\n{usage}"));
    }
    if value.trim().is_empty() {
        return Err(format!("`{flag}` needs a non-empty value\n\n{usage}"));
    }
    *slot = Some(value);
    Ok(())
}
