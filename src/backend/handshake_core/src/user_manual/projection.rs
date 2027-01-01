//! MT-205 UserManualVisualDebugProof: deterministic page projections with
//! STABLE selectors so manual pages are provably readable, navigable, and
//! linkable from product surfaces.
//!
//! Two formats (projections only — embedded SurrealDB rows stay authority):
//! * HTML — semantic structure with `data-hs-manual-*` attributes on every
//!   addressable element (visual-debug law: stable element identifiers).
//!   Section bodies are markdown ESCAPED into the HTML (this crate bundles no
//!   markdown renderer; the desktop app renders markdown with its own
//!   bundled renderer — the projection guarantees structure + selectors +
//!   lossless text, which is what DOM-level assertions need).
//! * Markdown — `<topic>`-tagged projection matching the repo prose format
//!   (topic id per section, blank-line padding).
//!
//! GUI declaration (MT-205 contract: "use visual debugging or declare why no
//! GUI surface exists"): the operator-facing manual panel is owned by the
//! CONCURRENT frontend lane (app/** — DEC-001/DEC-002 unified work surface).
//! The backend proof here is DOM-equivalent: the HTML projection is asserted
//! at runtime for stable selectors, escaped (non-overlapping) text, ordered
//! sections, and resolvable navigation links; the frontend panel consumes
//! THIS projection, so its selectors are pinned before the panel lands.

use super::store::{UserManualAnchor, UserManualPage, UserManualSection};

/// Render a manual page as semantic HTML with stable selectors.
pub fn render_page_html(
    page: &UserManualPage,
    sections: &[UserManualSection],
    anchors: &[UserManualAnchor],
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "<article data-hs-manual-page=\"{}\" data-hs-manual-version=\"{}\" data-hs-manual-kind=\"{}\">\n",
        attr_escape(&page.slug),
        attr_escape(&page.manual_version),
        attr_escape(&page.page_kind),
    ));
    out.push_str(&format!(
        "<h1 data-hs-manual-title=\"{}\">{}</h1>\n",
        attr_escape(&page.slug),
        text_escape(&page.title)
    ));
    for section in sections {
        out.push_str(&format!(
            "<section data-hs-manual-section=\"{}\" data-hs-section-kind=\"{}\" data-hs-section-position=\"{}\">\n",
            attr_escape(&section.section_id),
            attr_escape(&section.section_kind),
            section.position,
        ));
        out.push_str(&format!("<h2>{}</h2>\n", text_escape(&section.title)));
        out.push_str(&format!(
            "<div class=\"hs-manual-md\" data-hs-manual-md=\"true\">{}</div>\n",
            text_escape(&section.body_md)
        ));
        out.push_str("</section>\n");
    }
    if !anchors.is_empty() {
        out.push_str("<nav data-hs-manual-links=\"true\">\n<ul>\n");
        for anchor in anchors {
            let href = match anchor.anchor_kind.as_str() {
                "page_link" => format!("/usermanual/pages/{}", anchor.anchor_value),
                "http_route" => anchor.anchor_value.clone(),
                _ => String::new(),
            };
            out.push_str(&format!(
                "<li data-hs-manual-link=\"{}\" data-hs-anchor-kind=\"{}\"{}>{}{}</li>\n",
                attr_escape(&anchor.anchor_value),
                attr_escape(&anchor.anchor_kind),
                if href.is_empty() {
                    String::new()
                } else {
                    format!(" data-hs-href=\"{}\"", attr_escape(&href))
                },
                if anchor.http_method.is_empty() {
                    String::new()
                } else {
                    format!("{} ", text_escape(&anchor.http_method))
                },
                text_escape(&anchor.anchor_value),
            ));
        }
        out.push_str("</ul>\n</nav>\n");
    }
    out.push_str("</article>\n");
    out
}

/// Render a stored manual page as a `<topic>`-tagged markdown projection.
pub fn render_page_markdown(
    page: &UserManualPage,
    sections: &[UserManualSection],
    anchors: &[UserManualAnchor],
) -> String {
    page_markdown(
        page,
        sections,
        anchors,
        &format!("\"{}\"", page.updated_at.to_rfc3339()),
        "This is an on-demand projection. The embedded SurrealDB UserManual rows remain canonical.",
    )
}

/// Render a page of the compiled-in corpus, which has no stored row and no time of change.
pub fn render_builtin_page_markdown(
    page: &UserManualPage,
    sections: &[UserManualSection],
    anchors: &[UserManualAnchor],
) -> String {
    page_markdown(
        page,
        sections,
        anchors,
        "null",
        "This is an on-demand projection of the manual built into the program. No workspace is mounted, \
         so no stored row was read.",
    )
}

fn page_markdown(
    page: &UserManualPage,
    sections: &[UserManualSection],
    anchors: &[UserManualAnchor],
    updated_at: &str,
    origin: &str,
) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("file_id: usermanual-{}\n", page.slug));
    out.push_str("file_kind: UserManualPageProjection\n");
    out.push_str(&format!("manual_version: \"{}\"\n", page.manual_version));
    out.push_str(&format!("updated_at: {updated_at}\n"));
    out.push_str("---\n\n");
    out.push_str(&format!("# {}\n\n", page.title));
    out.push_str(&format!("{origin}\n\n"));
    for section in sections {
        out.push_str(&format!(
            "<topic id=\"{}-{}\" status=\"current\" version=\"{}\" summary=\"{}\">\n\n",
            attr_escape(&page.slug),
            section.position,
            attr_escape(&page.manual_version),
            attr_escape(&section.title),
        ));
        out.push_str(&format!("## {}\n\n", section.title));
        out.push_str(&section.body_md);
        out.push_str("\n\n</topic>\n\n");
    }
    if !anchors.is_empty() {
        out.push_str(&format!(
            "<topic id=\"{}-anchors\" status=\"current\" version=\"{}\" summary=\"Anchors\">\n\n",
            attr_escape(&page.slug),
            attr_escape(&page.manual_version),
        ));
        out.push_str("## Anchors\n\n");
        for anchor in anchors {
            if anchor.http_method.is_empty() {
                out.push_str(&format!(
                    "- `{}`: `{}`\n",
                    anchor.anchor_kind, anchor.anchor_value
                ));
            } else {
                out.push_str(&format!(
                    "- `{}`: `{} {}`\n",
                    anchor.anchor_kind, anchor.http_method, anchor.anchor_value
                ));
            }
        }
        out.push_str("\n</topic>\n\n");
    }
    out
}

fn attr_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn text_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
