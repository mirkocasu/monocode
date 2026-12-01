//! Text formatting shared across surfaces: counts, sizes, shortcut
//! modifiers and file names.

/// The modifier labels shortcut hints are spelled with.
pub(crate) const MOD: &str = if cfg!(target_os = "macos") {
    "⌘"
} else {
    "Ctrl+"
};
pub(crate) const SHIFT: &str = if cfg!(target_os = "macos") {
    "⇧"
} else {
    "Shift+"
};

/// The last component of a `/` path.
pub(crate) fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `1234567` as `1,234,567`.
pub(crate) fn format_integer(value: i64) -> String {
    let digits = value.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if value < 0 { format!("-{out}") } else { out }
}

/// 1.2K, 48K, 3.4M; plain numbers keep `step`'s decimals.
pub(crate) fn compact(value: f64, step: f64) -> String {
    let trim = |s: String| {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            s
        }
    };
    let abs = value.abs();
    if abs >= 1e9 {
        format!("{}B", trim(format!("{:.1}", value / 1e9)))
    } else if abs >= 1e6 {
        format!("{}M", trim(format!("{:.1}", value / 1e6)))
    } else if abs >= 1e4 {
        format!("{}K", trim(format!("{:.1}", value / 1e3)))
    } else {
        // As many decimals as the step has: 0.25 needs two, 0.5 one.
        let decimals = (0..4)
            .find(|d| {
                let scaled = step.abs() * 10f64.powi(*d);
                (scaled - scaled.round()).abs() < 1e-6
            })
            .unwrap_or(4) as usize;
        trim(format!("{value:.decimals$}"))
    }
}

/// A process size: `<1 MB`, whole megabytes, or gigabytes with a decimal.
pub(crate) fn format_memory(bytes: u64) -> String {
    let mb = bytes as f64 / 1024. / 1024.;
    if mb >= 1024. {
        format!("{:.1} GB", mb / 1024.)
    } else if mb < 1. {
        "<1 MB".into()
    } else {
        format!("{} MB", mb.round())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_reads_like_the_react_dialog() {
        assert_eq!(crate::ui::format_memory(512 * 1024), "<1 MB");
        assert_eq!(crate::ui::format_memory(300 * 1024 * 1024), "300 MB");
        assert_eq!(
            crate::ui::format_memory(3 * 1024 * 1024 * 1024 / 2),
            "1.5 GB"
        );
    }

    #[test]
    fn integers_group_thousands() {
        assert_eq!(format_integer(1234567), "1,234,567");
        assert_eq!(format_integer(12), "12");
        assert_eq!(format_integer(-1000), "-1,000");
    }

    #[test]
    fn compact_abbreviates_large_values_and_keeps_the_steps_decimals() {
        assert_eq!(compact(48_210., 1.), "48.2K");
        assert_eq!(compact(0.25, 0.25), "0.25");
        assert_eq!(compact(2_500_000., 1.), "2.5M");
    }
}
