//! Lucide icon constants. Codepoints come from lucide-static 1.94.0 `font/info.json`;
//! the glyphs live in `assets/fonts/lucide-subset.ttf` (see its README). Render them with
//! `fonts::icon(size)`: in the text fonts these codepoints belong to other glyphs.

pub const SEARCH: &str = "\u{e151}"; // search
pub const X: &str = "\u{e1b2}"; // x
pub const CHEVRON_DOWN: &str = "\u{e06d}"; // chevron-down
pub const CHEVRON_RIGHT: &str = "\u{e06f}"; // chevron-right
pub const TRASH: &str = "\u{e18e}"; // trash-2
pub const COPY: &str = "\u{e09e}"; // copy
pub const CHECK: &str = "\u{e06c}"; // check
#[allow(dead_code)] // For the update notice, which comes later.
pub const EXTERNAL_LINK: &str = "\u{e0b9}"; // external-link
pub const REFRESH: &str = "\u{e145}"; // refresh-cw
pub const CLOCK: &str = "\u{e087}"; // clock
pub const ACTIVITY: &str = "\u{e038}"; // activity
pub const ALERT: &str = "\u{e193}"; // triangle-alert
pub const FILE_TEXT: &str = "\u{e0cc}"; // file-text
pub const INBOX: &str = "\u{e0f7}"; // inbox
pub const LIST_CHECKS: &str = "\u{e1d0}"; // list-checks
pub const FILTER_X: &str = "\u{e3b5}"; // filter-x
#[allow(dead_code)] // For the update notice, which comes later.
pub const UPDATE: &str = "\u{e078}"; // circle-arrow-down

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_is_one_private_use_char() {
        for icon in [
            SEARCH,
            X,
            CHEVRON_DOWN,
            CHEVRON_RIGHT,
            TRASH,
            COPY,
            CHECK,
            EXTERNAL_LINK,
            REFRESH,
            CLOCK,
            ACTIVITY,
            ALERT,
            FILE_TEXT,
            INBOX,
            LIST_CHECKS,
            FILTER_X,
            UPDATE,
        ] {
            let mut chars = icon.chars();
            let c = chars.next().unwrap();
            assert!(chars.next().is_none());
            assert!(('\u{e000}'..='\u{f8ff}').contains(&c));
        }
    }
}
