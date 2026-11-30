//! The `*` wildcard of the event type lists of a filter.

/// Whether `text` matches `pattern`, in which each `*` stands for any run of characters.
///
/// Without a `*` the two must be equal. The match is over the whole of `text`.
pub(super) fn matches(pattern: &str, text: &str) -> bool {
    let mut segments = pattern.split('*');
    let Some(head) = segments.next() else {
        return false;
    };
    let Some(after_head) = text.strip_prefix(head) else {
        return false;
    };
    let Some(tail) = segments.next_back() else {
        return after_head.is_empty();
    };
    let mut rest = after_head;
    for segment in segments {
        let Some((_skipped, after)) = rest.split_once(segment) else {
            return false;
        };
        rest = after;
    }
    rest.ends_with(tail)
}
