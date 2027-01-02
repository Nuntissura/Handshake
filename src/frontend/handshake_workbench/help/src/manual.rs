//! Reads the user manual of the backend. Everybody may read it, also before signing in.

use std::time::Duration;

use handshake_backend_connection::{send_error_detail, shared_client};
use serde::de::DeserializeOwned;
use serde::Deserialize;

const LONGEST_WAIT: Duration = Duration::from_secs(5);
/// More than the manual has.
const ALL: &str = "500";

/// A page in the list, or a place where the searched words stand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The name of its page in the manual.
    pub page: String,
    pub title: String,
    /// The words around what was found.
    pub excerpt: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ManualPage {
    pub title: String,
    pub sections: Vec<Section>,
    /// The pages that it names.
    pub links: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct Section {
    pub title: String,
    #[serde(rename = "body_md")]
    pub text: String,
}

#[derive(Deserialize)]
struct Listed {
    pages: Vec<Named>,
}

#[derive(Deserialize)]
struct Named {
    #[serde(default)]
    slug: String,
    title: String,
}

#[derive(Deserialize)]
struct Found {
    results: Vec<Hit>,
}

#[derive(Deserialize)]
struct Hit {
    page_slug: Option<String>,
    title: String,
    excerpt: String,
}

#[derive(Deserialize)]
struct Opened {
    page: Named,
    sections: Vec<Section>,
    anchors: Vec<Anchor>,
}

#[derive(Deserialize)]
struct Anchor {
    anchor_kind: String,
    anchor_value: String,
}

#[derive(Clone)]
pub(crate) struct Manual {
    address: String,
}

impl Manual {
    pub fn new(address: &str) -> Self {
        Self { address: format!("{address}/usermanual") }
    }

    pub async fn pages(&self) -> Result<Vec<Entry>, String> {
        let listed: Listed = self.get("pages", &[("limit", ALL)]).await?;
        let entry = |page: Named| Entry { page: page.slug, title: page.title, excerpt: String::new() };
        Ok(listed.pages.into_iter().map(entry).collect())
    }

    pub async fn search(&self, words: &str) -> Result<Vec<Entry>, String> {
        let found: Found = self.get("search", &[("q", words)]).await?;
        // A tool of a model is described on no page.
        let entry = |hit: Hit| Some(Entry { page: hit.page_slug?, title: hit.title, excerpt: hit.excerpt });
        Ok(found.results.into_iter().filter_map(entry).collect())
    }

    /// `name` is one of [`Entry::page`] or [`ManualPage::links`].
    pub async fn page(&self, name: &str) -> Result<ManualPage, String> {
        let opened: Opened = self.get(&format!("pages/{name}"), &[]).await?;
        let links = opened.anchors.into_iter().filter(|anchor| anchor.anchor_kind == "page_link");
        Ok(ManualPage {
            title: opened.page.title,
            sections: opened.sections,
            links: links.map(|link| link.anchor_value).collect(),
        })
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T, String> {
        let request = shared_client().get(format!("{}/{path}", self.address)).query(query).timeout(LONGEST_WAIT);
        let not_there = |error: reqwest::Error| format!("The help cannot be read now: {}", send_error_detail(&error));
        let response = request.send().await.map_err(not_there)?.error_for_status().map_err(not_there)?;
        response.json().await.map_err(not_there)
    }
}
