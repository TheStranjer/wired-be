//! How much memory a run of the embedding models took.

use std::fs;

/// The process's peak resident memory in KiB, when the platform tells.
///
/// Read from `/proc/self/status`.
#[must_use]
pub fn peak_rss_kb() -> Option<i64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    parse_vm_hwm(&status)
}

/// The `VmHWM` value of a `/proc/<pid>/status` text, in KiB.
fn parse_vm_hwm(status: &str) -> Option<i64> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The high-water mark is read off its own line.
    #[test]
    fn parse_vm_hwm_reads_the_high_water_mark() {
        let status = "Name:\twired-be\nVmPeak:\t  999999 kB\nVmHWM:\t  123456 kB\n";
        assert_eq!(parse_vm_hwm("VmHWM:\t  123456 kB"), Some(123_456), "alone");
        assert_eq!(parse_vm_hwm(status), Some(123_456), "among other lines");
    }

    /// A text without a readable line gives nothing.
    #[test]
    fn parse_vm_hwm_without_the_line_is_none() {
        for status in ["", "VmRSS:\t 12 kB", "VmHWM:", "VmHWM:\t lots kB"] {
            assert_eq!(parse_vm_hwm(status), None, "{status:?}");
        }
    }

    /// Linux always tells.
    #[cfg(target_os = "linux")]
    #[test]
    fn peak_rss_kb_is_known_on_linux() {
        assert!(
            peak_rss_kb().is_some_and(|kib| kib > 0),
            "a running process"
        );
    }
}
