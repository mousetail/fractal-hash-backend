//! Fetching and caching of the client's `categories.yaml`, keyed by git commit.
//!
//! Both the category-medians analysis and the stats-submission validation need
//! to map a ping's `gitCommit` to the category configuration the client was
//! built from. The config is fetched from the client repository at that commit
//! and cached forever; failed fetches are negatively cached for a short while.

use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use unicode_normalization::UnicodeNormalization;

const CONFIG_REPO: &str = "mousetail/connections-extreme";
const CONFIG_PATH: &str = "src/data/categories.yaml";
const CONFIG_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a failed config fetch is remembered before it may be retried.
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(60);

/// The enabled categories of one client build, plus a word → category index.
pub(crate) struct CategoryConfig {
    pub(crate) categories: Vec<CategoryDef>,
    /// Normalized word → index into `categories`.
    pub(crate) word_to_category: HashMap<String, usize>,
}

impl CategoryConfig {
    /// Whether `id` names an enabled category in this config.
    pub(crate) fn has_category(&self, id: &str) -> bool {
        self.categories.iter().any(|category| category.id == id)
    }
}

pub(crate) struct CategoryDef {
    pub(crate) id: String,
    pub(crate) items: HashSet<String>,
}

#[derive(Deserialize)]
struct CategoriesFile {
    categories: Vec<CategoryEntry>,
}

#[derive(Deserialize)]
struct CategoryEntry {
    id: String,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    items: Vec<String>,
}

/// Normalize item text the same way the client does: Unicode NFKC, trim,
/// collapse runs of whitespace to one space, lowercase.
pub(crate) fn normalize_word(text: &str) -> String {
    let normalized: String = text.nfkc().collect();
    let mut collapsed = String::with_capacity(normalized.len());
    let mut pending_space = false;
    for ch in normalized.trim().chars() {
        if ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !collapsed.is_empty() {
                collapsed.push(' ');
            }
            pending_space = false;
            collapsed.push(ch);
        }
    }
    collapsed.to_lowercase()
}

/// A config can only be fetched for a full 40-character lowercase hex commit.
/// Local/dirty builds send `"unknown"` or `<hash>-dirty`; those are skipped.
pub(crate) fn is_valid_commit(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn build_config(file: CategoriesFile) -> CategoryConfig {
    let mut categories = Vec::new();
    let mut word_to_category = HashMap::new();
    for entry in file.categories {
        if !entry.enabled {
            continue;
        }
        let items: HashSet<String> = entry
            .items
            .iter()
            .map(|item| normalize_word(item))
            .filter(|item| !item.is_empty())
            .collect();
        if items.is_empty() {
            continue;
        }
        let index = categories.len();
        for item in &items {
            word_to_category.insert(item.clone(), index);
        }
        categories.push(CategoryDef {
            id: entry.id,
            items,
        });
    }
    CategoryConfig {
        categories,
        word_to_category,
    }
}

/// Fetches and caches parsed category configs, keyed by git commit.
pub(crate) struct ConfigCache {
    client: reqwest::Client,
    configs: HashMap<String, Arc<CategoryConfig>>,
    failed: HashMap<String, Instant>,
}

impl ConfigCache {
    pub(crate) fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            configs: HashMap::new(),
            failed: HashMap::new(),
        }
    }

    /// Cache a config for `commit` without fetching it. Used by tests.
    #[cfg(test)]
    pub(crate) fn insert(&mut self, commit: &str, config: CategoryConfig) {
        self.configs.insert(commit.to_string(), Arc::new(config));
    }

    /// The config for `commit`, fetching and caching it on first use.
    ///
    /// Returns `None` for an invalid/dirty commit or a fetch that failed (or is
    /// still negatively cached); callers treat that as "cannot verify".
    pub(crate) async fn get(&mut self, commit: &str) -> Option<Arc<CategoryConfig>> {
        if let Some(config) = self.configs.get(commit) {
            return Some(config.clone());
        }
        if !is_valid_commit(commit) {
            return None;
        }
        if let Some(failed_at) = self.failed.get(commit)
            && failed_at.elapsed() < NEGATIVE_CACHE_TTL
        {
            return None;
        }

        let url = format!(
            "https://raw.githubusercontent.com/{}/{}/{}",
            CONFIG_REPO, commit, CONFIG_PATH
        );
        let fetched = match self.client.get(&url).timeout(CONFIG_TIMEOUT).send().await {
            Ok(response) if response.status().is_success() => match response.bytes().await {
                Ok(bytes) => {
                    let text = String::from_utf8_lossy(&bytes);
                    serde_yaml::from_str::<CategoriesFile>(&text)
                        .ok()
                        .map(build_config)
                }
                Err(_) => None,
            },
            _ => None,
        };

        match fetched {
            Some(config) => {
                let config = Arc::new(config);
                self.configs.insert(commit.to_string(), config.clone());
                self.failed.remove(commit);
                Some(config)
            }
            None => {
                self.failed.insert(commit.to_string(), Instant::now());
                None
            }
        }
    }
}

impl Default for ConfigCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_enabled_categories() {
        let yaml = r#"
categories:
  - id: travel
    name: "Travel"
    enabled: true
    items:
      - "Permit"
      - "Visa"
  - id: disabled
    name: "Disabled"
    enabled: false
    items:
      - "Nope"
"#;
        let file: CategoriesFile = serde_yaml::from_str(yaml).unwrap();
        let config = build_config(file);
        assert_eq!(config.categories.len(), 1);
        assert_eq!(config.categories[0].id, "travel");
        assert!(config.categories[0].items.contains("permit"));
        assert!(config.categories[0].items.contains("visa"));
        assert_eq!(config.word_to_category.get("permit"), Some(&0));
        assert_eq!(config.word_to_category.get("visa"), Some(&0));
        assert!(config.has_category("travel"));
        assert!(!config.has_category("disabled"));
    }

    #[test]
    fn parses_realistic_category_ids_and_items() {
        let yaml = r#"
categories:
  - id: TF2 Weapons
    name: TF2 Weapons
    enabled: true
    items:
      - "FTL: Faster than Light"
      - Gary, the Cryptofacist
      - 3-headed expert
"#;
        let file: CategoriesFile = serde_yaml::from_str(yaml).unwrap();
        let config = build_config(file);
        assert_eq!(config.categories.len(), 1);
        assert_eq!(config.categories[0].id, "TF2 Weapons");
        assert!(
            config.categories[0]
                .items
                .contains("ftl: faster than light")
        );
        assert!(
            config.categories[0]
                .items
                .contains("gary, the cryptofacist")
        );
        assert!(config.categories[0].items.contains("3-headed expert"));
    }
}
