//! Read-only Modrinth discovery, adapted from VN Launcher (MIT).
//! Attribution: third_party/vn-launcher/LICENSE. No file writes or installation.
use serde::{Deserialize, Serialize};
use std::{io::Read, time::Duration};

const MAX_RESPONSE: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SearchHit {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub author: String,
    pub downloads: u64,
}

#[derive(Deserialize)]
struct SearchResponse {
    hits: Vec<SearchHit>,
}

fn facets(kind: &str, version: &str, loader: &str) -> Result<String, String> {
    if !matches!(kind, "mod" | "modpack" | "resourcepack" | "shader") {
        return Err("Unsupported content type".into());
    }
    if version.is_empty()
        || version.len() > 64
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err("Enter an exact Minecraft version".into());
    }
    if !matches!(
        loader,
        "vanilla" | "forge" | "fabric" | "neoforge" | "quilt"
    ) {
        return Err("Unsupported loader".into());
    }
    let mut filters = vec![
        vec![format!("project_type:{kind}")],
        vec![format!("versions:{version}")],
    ];
    if matches!(kind, "mod" | "modpack") {
        if loader == "vanilla" {
            return Err("Select an explicit mod loader for mods and modpacks".into());
        }
        filters.push(vec![format!("categories:{loader}")]);
    }
    serde_json::to_string(&filters).map_err(|e| e.to_string())
}

pub fn search(
    kind: &str,
    query: &str,
    version: &str,
    loader: &str,
) -> Result<Vec<SearchHit>, String> {
    if query.len() > 256 || query.chars().any(char::is_control) {
        return Err("Invalid search query".into());
    }
    let filters = facets(kind, version, loader)?;
    let index = if query.trim().is_empty() {
        "downloads"
    } else {
        "relevance"
    };
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .user_agent("1doiliemkhoet/tlauchcraft (https://github.com/1doiliemkhoet/tlauchcraft)")
        .build()
        .map_err(|_| "Cannot initialize Modrinth client")?;
    let response = client
        .get("https://api.modrinth.com/v2/search")
        .query(&[
            ("query", query.trim()),
            ("facets", filters.as_str()),
            ("index", index),
            ("limit", "30"),
        ])
        .send()
        .map_err(|_| "Cannot reach Modrinth")?;
    if !response.status().is_success() {
        return Err(format!("Modrinth HTTP {}", response.status()));
    }
    let mut body = Vec::new();
    response
        .take(MAX_RESPONSE + 1)
        .read_to_end(&mut body)
        .map_err(|_| "Cannot read Modrinth response")?;
    if body.len() as u64 > MAX_RESPONSE {
        return Err("Modrinth response too large".into());
    }
    let result: SearchResponse =
        serde_json::from_slice(&body).map_err(|_| "Invalid Modrinth response")?;
    if result.hits.len() > 30 {
        return Err("Unexpected Modrinth result count".into());
    }
    Ok(result.hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_forge_filters() {
        let got: serde_json::Value =
            serde_json::from_str(&facets("mod", "1.20.1", "forge").unwrap()).unwrap();
        assert_eq!(
            got,
            serde_json::json!([
                ["project_type:mod"],
                ["versions:1.20.1"],
                ["categories:forge"]
            ])
        );
    }

    #[test]
    fn vanilla_never_silently_becomes_fabric() {
        assert!(facets("mod", "1.21.1", "vanilla").is_err());
        assert!(facets("modpack", "1.21.1", "vanilla").is_err());
    }

    #[test]
    fn resource_pack_does_not_require_loader() {
        let got: serde_json::Value =
            serde_json::from_str(&facets("resourcepack", "1.21.1", "vanilla").unwrap()).unwrap();
        assert_eq!(
            got,
            serde_json::json!([["project_type:resourcepack"], ["versions:1.21.1"]])
        );
    }

    #[test]
    fn rejects_invalid_filter_inputs() {
        assert!(facets("unknown", "1.20.1", "forge").is_err());
        assert!(facets("mod", "1.20.1\"],[\"versions:other", "forge").is_err());
        assert!(facets("mod", "1.20.1", "unknown").is_err());
    }
}
