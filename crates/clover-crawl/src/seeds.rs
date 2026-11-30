//! Seed list (`seeds.toml`) and parsing of hand-entered contract ids and links.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use freenet_stdlib::prelude::ContractInstanceId;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct SeedFile {
    contract: Vec<ContractSeed>,
}

#[derive(Debug, Deserialize)]
struct ContractSeed {
    id: String,
}

/// Contract ids of the `[[contract]]` entries. Other tables are for later crawler steps.
pub fn load(path: &Path) -> Result<Vec<String>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let file: SeedFile =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    file.contract
        .iter()
        .map(|c| parse_id(&c.id).with_context(|| format!("seed in {}", path.display())))
        .collect()
}

/// A contract id from a bare id or a link: `freenet:<id>`, `freenet://<id>`,
/// `…/v1/contract/web/<id>/…`, `…freenet.org/open#<id>`.
pub fn parse_id(input: &str) -> Result<String> {
    let input = input.trim();
    let rest = if let Some(r) = input.strip_prefix("freenet://") {
        r
    } else if let Some(r) = input.strip_prefix("freenet:") {
        r
    } else if let Some((_, r)) = input.split_once("/v1/contract/web/") {
        r
    } else if let Some((_, r)) = input.split_once("freenet.org/open#") {
        r
    } else {
        input
    };
    let id = rest
        .split(['/', '#', '?'])
        .next()
        .ok_or_else(|| anyhow!("no contract id in {input:?}"))?;
    let parsed = ContractInstanceId::from_base58(id)
        .map_err(|e| anyhow!("{id:?} is not a contract id: {e}"))?;
    // `from_base58` accepts short inputs; a canonical round trip means exactly 32 bytes.
    if parsed.encode() != id {
        bail!("{id:?} is not a 32-byte contract id");
    }
    Ok(id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";

    #[test]
    fn parses_ids_and_links() {
        for input in [
            ID.to_string(),
            format!("freenet:{ID}"),
            format!("freenet://{ID}/index.html"),
            format!("http://127.0.0.1:7509/v1/contract/web/{ID}/"),
            format!("https://freenet.org/open#{ID}"),
        ] {
            assert_eq!(parse_id(&input).unwrap(), ID, "{input}");
        }
        assert!(parse_id("E4m5WbaC4cdbpDjL").is_err());
        assert!(parse_id("not base58 0OIl").is_err());
    }

    #[test]
    fn repo_seed_file_loads() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../seeds.toml");
        let seeds = load(&path).unwrap();
        assert_eq!(seeds.len(), 12);
        assert!(seeds.contains(&crate::extract::freenames::registry_id()));
    }
}
