//! Seed list (`seeds.toml`) and parsing of hand-entered contract ids and links.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use freenet_stdlib::prelude::ContractInstanceId;
use serde::Deserialize;

use crate::extract::links::normalize_code_url;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedFile {
    contract: Vec<ContractSeed>,
    #[serde(default)]
    river_room: Vec<RiverRoomSeed>,
    #[serde(default)]
    pointer: Vec<ContractSeed>,
    #[serde(default)]
    source: Vec<SourceSeed>,
}

#[derive(Debug, Deserialize)]
struct ContractSeed {
    id: String,
    #[allow(dead_code)]
    what: Option<String>,
    #[allow(dead_code)]
    found_in: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RiverRoomSeed {
    owner: String,
    #[allow(dead_code)]
    what: Option<String>,
    #[allow(dead_code)]
    found_in: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SourceSeed {
    contract: String,
    repo: String,
    #[allow(dead_code)]
    what: Option<String>,
}

/// Everything `seeds.toml` gives the crawler.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Seeds {
    /// `[[contract]]` ids, enqueued as seeds.
    pub contracts: Vec<String>,
    /// `[[river_room]]` owner verifying keys (base58, 32 bytes).
    pub river_owners: Vec<String>,
    /// `[[source]]` entries: `(contract id, normalized repo URL)`, confidence high.
    pub sources: Vec<(String, String)>,
    /// `[[pointer]]` ids. Documentation: the crawler resolves the ids the River, Atlas and Delta
    /// extractors pin, and a test checks they match these.
    pub pointers: Vec<String>,
}

pub fn load(path: &Path) -> Result<Seeds> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let file: SeedFile =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let ctx = || format!("seed in {}", path.display());
    let ids = |list: &[ContractSeed]| -> Result<Vec<String>> {
        list.iter()
            .map(|c| parse_id(&c.id).with_context(ctx))
            .collect()
    };
    let river_owners = file
        .river_room
        .iter()
        .map(|r| {
            parse_id(&r.owner)
                .with_context(|| format!("river_room owner {:?}", r.owner))
                .with_context(ctx)
        })
        .collect::<Result<_>>()?;
    let sources = file
        .source
        .iter()
        .map(|s| {
            let contract = parse_id(&s.contract).with_context(ctx)?;
            let repo = normalize_code_url(&s.repo)
                .with_context(|| format!("source repo {:?} is not a code-host repo URL", s.repo))
                .with_context(ctx)?;
            Ok((contract, repo))
        })
        .collect::<Result<_>>()?;
    Ok(Seeds {
        contracts: ids(&file.contract)?,
        river_owners,
        sources,
        pointers: ids(&file.pointer)?,
    })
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
        assert_eq!(seeds.contracts.len(), 20);
        let has = |id: &str| seeds.contracts.iter().any(|c| c == id);
        assert!(has(&crate::extract::freenames::registry_id()));
        assert!(has(&crate::extract::radica::directory_id()));
        for id in crate::extract::calliope::seed_ids() {
            assert!(has(&id), "{id}");
        }
        for dir in crate::extract::freebird::directory_ids() {
            assert!(has(&dir), "{dir}");
        }
        assert_eq!(
            seeds.river_owners,
            [crate::extract::river::OFFICIAL_ROOM_OWNER]
        );
        for p in crate::crawl::POINTERS {
            assert!(seeds.pointers.iter().any(|x| x == p), "{p}");
        }
        assert_eq!(seeds.sources.len(), 6);
        assert!(seeds.sources.contains(&(
            "CDC7PTxNxfaNnJ3RJs8UrNHTScpT2NTujhvUiwirVejE".to_string(),
            "https://github.com/scobru/freenames".to_string()
        )));
    }
}
