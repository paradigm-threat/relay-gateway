//! Shared CSS length helpers for desktop/OS tip hosts (and future native paths).
//!
//! Keeps rem/em/px parsing in one place so relay-runtime `desktop_style` does not
//! reimplement the same rules.

/// Root font size used for `rem` → px (CSS default).
pub const REM_BASE: f32 = 16.0;

/// Parse a CSS length into px. Returns `None` for `%`, `auto`, or unparsable values.
pub fn parse_length_px(value: &str, parent_font_px: f32) -> Option<f32> {
    let trimmed = value.trim();
    if trimmed == "100%" || trimmed == "auto" || trimmed.ends_with('%') {
        return None;
    }
    if trimmed.ends_with("rem") {
        let rem = trimmed.trim_end_matches("rem").trim().parse::<f32>().ok()?;
        return Some(rem * REM_BASE);
    }
    if trimmed.ends_with("em") {
        let em = trimmed.trim_end_matches("em").trim().parse::<f32>().ok()?;
        let parent = if parent_font_px > 0.0 {
            parent_font_px
        } else {
            REM_BASE
        };
        return Some(em * parent);
    }
    if trimmed.ends_with("px") {
        return trimmed.trim_end_matches("px").trim().parse().ok();
    }
    trimmed.parse().ok()
}

/// Format a px value for desktop style maps (`14px` / `14.50px`).
pub fn format_px(px: f32) -> String {
    if (px - px.round()).abs() < 0.01 {
        format!("{}px", px.round() as i32)
    } else {
        format!("{px:.2}px")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rem_to_px() {
        assert_eq!(parse_length_px("0.875rem", REM_BASE), Some(14.0));
    }

    #[test]
    fn em_uses_parent() {
        assert_eq!(parse_length_px("2em", 10.0), Some(20.0));
    }

    #[test]
    fn percent_is_none() {
        assert_eq!(parse_length_px("100%", REM_BASE), None);
    }
}
