// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.
//! linux-sbx: the `href` a semantic_v2 outline line shows for a link
//! (#550 F2c, #873 item 4; the shape is design question 13, option A).
//!
//! The attribute is resolved against the document's base URL, the fragment is
//! dropped (it names a place on the same page, not a destination), and the
//! result is cut to [`MAX_HREF_CHARS`] so a page of long links cannot grow the
//! snapshot past its node budget by much. A `javascript:` link shows only its
//! scheme: the script is page text, not a destination.

use url::Url;

pub(crate) const MAX_HREF_CHARS: usize = 160;

/// The outline form of `raw` (an `href` attribute) on a document whose base
/// URL is `base`; `None` for an empty attribute.
pub(crate) fn outline_href(raw: &str, base: Option<&str>) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw
        .get(..11)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("javascript:"))
    {
        return Some("javascript:".to_owned());
    }
    let resolved = base
        .and_then(|base| Url::parse(base).ok())
        .map_or_else(|| Url::parse(raw), |base| base.join(raw));
    let text = match resolved {
        Ok(mut url) => {
            url.set_fragment(None);
            url.to_string()
        }
        Err(_) => raw.split('#').next().unwrap_or_default().to_owned(),
    };
    if text.is_empty() {
        return None;
    }
    if text.chars().count() <= MAX_HREF_CHARS {
        return Some(text);
    }
    let mut cut: String = text.chars().take(MAX_HREF_CHARS - 1).collect();
    cut.push('…');
    Some(cut)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_links_resolve_against_the_base_and_lose_the_fragment() {
        let base = Some("https://shop.test/list/page?q=1");
        assert_eq!(
            outline_href("item/7?ref=a#reviews", base).as_deref(),
            Some("https://shop.test/list/item/7?ref=a")
        );
        assert_eq!(
            outline_href("/search?q=red+shoes", base).as_deref(),
            Some("https://shop.test/search?q=red+shoes")
        );
        assert_eq!(
            outline_href("https://other.test/x#top", base).as_deref(),
            Some("https://other.test/x")
        );
        assert_eq!(
            outline_href("#top", base).as_deref(),
            Some("https://shop.test/list/page?q=1")
        );
        assert_eq!(
            outline_href("mailto:a@b.test", base).as_deref(),
            Some("mailto:a@b.test")
        );
    }

    #[test]
    fn javascript_links_show_only_the_scheme() {
        assert_eq!(
            outline_href(" JavaScript:alert(document.cookie)", None).as_deref(),
            Some("javascript:")
        );
    }

    #[test]
    fn long_links_are_cut_to_the_limit_and_empty_ones_dropped() {
        let long = format!("https://a.test/{}", "x".repeat(400));
        let shown = outline_href(&long, None).unwrap();
        assert_eq!(shown.chars().count(), MAX_HREF_CHARS);
        assert!(shown.ends_with('…'));
        assert_eq!(outline_href("   ", Some("https://a.test/")), None);
        assert_eq!(
            outline_href("not a url#frag", None).as_deref(),
            Some("not a url")
        );
    }
}
