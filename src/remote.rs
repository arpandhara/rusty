use anyhow::{Context, Result};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use reqwest::Method;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use crate::auth::RemoteClient;

const WIRE_ENCODING: &str = "base64";

// ============================================================
// ADD REMOTE
// ============================================================

pub fn add_remote(repo_path: &Path, name: &str, url: &str) -> Result<()> {
    let _guard = crate::state::lock::begin(repo_path, crate::state::lock::Mutation::Normal)?;
    let config_path = crate::path_check::safe_join(repo_path, "config")?;

    let mut config = if config_path.exists() {
        let data = fs::read_to_string(&config_path)?;

        if data.trim().is_empty() {
            json!({
                "remotes": {}
            })
        } else {
            serde_json::from_str(&data)?
        }
    } else {
        json!({
            "remotes": {}
        })
    };

    config["remotes"][name] = json!(url.trim_end_matches('/'));

    let data = serde_json::to_string_pretty(&config)?;
    crate::state::index::write_bytes_atomic(&config_path, data.as_bytes())?;

    println!("Added remote '{}' -> {}", name, url);

    Ok(())
}

// ============================================================
// GET REMOTE URL
// ============================================================

pub fn get_remote(repo_path: &Path, name: &str) -> Result<String> {
    let config_path = crate::path_check::safe_join(repo_path, "config")?;

    let data = fs::read_to_string(config_path)?;
    let config: serde_json::Value = serde_json::from_str(&data)?;

    let url = config["remotes"][name].as_str().ok_or_else(|| {
        anyhow::anyhow!(
            "Remote '{}' not found. Run `rusty remote add origin <URL>` first.",
            name
        )
    })?;

    Ok(url.to_string())
}

// ============================================================
// SEND OBJECT
// ============================================================

pub fn send_object(
    origin: &str,
    object_type: &str,
    hash: &str,
    data: &[u8],
    creds: &RemoteClient,
) -> Result<()> {
    let body = json!({
        "type": object_type,
        "hash": hash,
        "data": BASE64.encode(data),
        "encoding": WIRE_ENCODING
    });

    let url = format!("{}/objects", origin.trim_end_matches('/'));

    let response = creds
        .request(Method::POST, &url, 30)?
        .json(&body)
        .send()
        .context("Could not reach remote")?;

    if !response.status().is_success() {
        let status = response.status();
        let body_str = response.text().unwrap_or_default();

        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            anyhow::bail!(
                "Authentication failed. Run `rusty login` to authenticate with your website email and PAT token.\nServer: {}",
                body_str
            );
        }

        anyhow::bail!(
            "Failed to send {} {}: ({}) {}",
            object_type,
            hash,
            status,
            body_str
        );
    }

    Ok(())
}

// ============================================================
// CHECK IF OBJECT EXISTS
// ============================================================

pub fn object_exists(origin: &str, hash: &str, creds: &RemoteClient) -> Result<bool> {
    let url = format!("{}/objects/{}/exists", origin.trim_end_matches('/'), hash);

    let response = creds
        .request(Method::GET, &url, 30)?
        .send()
        .context("Could not reach remote")?;

    if response.status().as_u16() == 404 {
        return Ok(false);
    }
    anyhow::ensure!(
        response.status().is_success(),
        "Object check failed ({})",
        response.status()
    );

    let data: serde_json::Value = response.json()?;

    data["exists"]
        .as_bool()
        .context("Invalid object existence response")
}

// ============================================================
// UPDATE REMOTE BRANCH REFERENCE
// ============================================================

pub fn update_ref(
    origin: &str,
    branch_ref: &str,
    commit_hash: &str,
    creds: &RemoteClient,
) -> Result<()> {
    let clean_branch = branch_ref.strip_prefix("refs/heads/").unwrap_or(branch_ref);

    let url = format!("{}/refs", origin.trim_end_matches('/'));

    let body = json!({
        "branch": clean_branch,
        "commitHash": commit_hash
    });

    let response = creds
        .request(Method::POST, &url, 30)?
        .json(&body)
        .send()
        .context("Could not reach remote")?;

    if !response.status().is_success() {
        let status = response.status();
        let body_str = response.text().unwrap_or_default();

        if status == reqwest::StatusCode::CONFLICT || status == reqwest::StatusCode::BAD_REQUEST {
            anyhow::bail!(
                "Updates were rejected because the remote contains work that you do not have locally. Run 'rusty pull' first.\nServer: {}",
                body_str
            );
        }

        anyhow::bail!(
            "Failed to update remote branch reference ({}): {}",
            status,
            body_str
        );
    }

    Ok(())
}

// ============================================================
// GET SINGLE REMOTE REF
// ============================================================

#[allow(dead_code)]
pub fn get_ref(origin: &str, branch: &str, creds: &RemoteClient) -> Result<String> {
    let url = format!("{}/refs/{}", origin.trim_end_matches('/'), branch);

    let response = creds
        .request(Method::GET, &url, 30)?
        .send()
        .context("Could not reach remote")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().unwrap_or_default();

        anyhow::bail!("Failed to get remote ref {} ({}): {}", branch, status, body);
    }

    let data: serde_json::Value = response.json()?;

    let hash = data["commitHash"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Remote response does not contain commitHash"))?;

    Ok(hash.to_string())
}

// ============================================================
// GET ALL REMOTE BRANCH REFERENCES
// ============================================================

pub fn get_all_refs(origin: &str, creds: &RemoteClient) -> Result<BTreeMap<String, String>> {
    let url = format!("{}/refs", origin.trim_end_matches('/'));

    let response = creds
        .request(Method::GET, &url, 30)?
        .send()
        .context("Could not reach remote")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().unwrap_or_default();

        anyhow::bail!("Could not fetch remote branches ({}): {}", status, body);
    }

    #[derive(serde::Deserialize)]
    struct RefList {
        branches: Vec<Branch>,
    }
    #[derive(serde::Deserialize)]
    struct Branch {
        branch: String,
        #[serde(rename = "commitHash")]
        hash: String,
    }
    let data: RefList = response.json().context("Malformed remote branch list")?;
    let mut refs = BTreeMap::new();
    for Branch { branch, hash } in data.branches {
        crate::state::refs::validate_branch_ref(&format!("refs/heads/{branch}"))?;
        crate::path_check::validate_object_hash(&hash)?;
        if branch.trim() != branch || refs.insert(branch, hash).is_some() {
            anyhow::bail!("Invalid or duplicate remote branch");
        }
    }
    for name in refs.keys() {
        if name
            .match_indices('/')
            .any(|(end, _)| refs.contains_key(&name[..end]))
        {
            anyhow::bail!("Conflicting remote branch paths: {name}");
        }
    }
    Ok(refs)
}

// ============================================================
// GET OBJECT FROM REMOTE
// ============================================================

fn get_object(origin: &str, hash: &str, creds: &RemoteClient) -> Result<FetchedObject> {
    let url = format!("{}/objects/{}", origin.trim_end_matches('/'), hash);

    let response = creds
        .request(Method::GET, &url, 30)?
        .send()
        .context("Could not reach remote")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().unwrap_or_default();

        anyhow::bail!("Failed to fetch object {} ({}): {}", hash, status, body);
    }

    let data: FetchedObject = response.json()?;
    if data.hash != hash {
        anyhow::bail!("Remote returned the wrong object for {hash}");
    }
    Ok(data)
}

// ============================================================
// BATCH OBJECTS: CHECK EXISTENCE
// ============================================================

#[derive(serde::Deserialize)]
pub struct BatchCheckResult {
    pub existing: Vec<String>,
    pub missing: Vec<String>,
}

pub fn check_objects_batch(
    origin: &str,
    hashes: &[String],
    creds: &RemoteClient,
) -> Result<BatchCheckResult> {
    if hashes.is_empty() {
        return Ok(BatchCheckResult {
            existing: Vec::new(),
            missing: Vec::new(),
        });
    }

    let Some(response) = creds.batch(origin, "batch-check", &json!({"hashes": hashes}))? else {
        let mut existing = Vec::new();
        let mut missing = Vec::new();
        for h in hashes {
            if object_exists(origin, h, creds)? {
                existing.push(h.clone());
            } else {
                missing.push(h.clone());
            }
        }
        return Ok(BatchCheckResult { existing, missing });
    };
    let result: BatchCheckResult = response.json().context("Malformed object check")?;
    let mut pending: HashSet<_> = hashes.iter().collect();
    for hash in result.existing.iter().chain(&result.missing) {
        anyhow::ensure!(
            pending.remove(hash),
            "Unexpected or duplicate object check result: {hash}"
        );
    }
    anyhow::ensure!(pending.is_empty(), "Incomplete object check response");
    Ok(result)
}

// ============================================================
// BATCH OBJECTS: SEND / STORE OBJECTS
// ============================================================

pub struct BatchObjectPayload {
    pub object_type: String,
    pub hash: String,
    pub data: Vec<u8>,
}

pub fn send_objects_batch(
    origin: &str,
    objects: &[BatchObjectPayload],
    creds: &RemoteClient,
) -> Result<()> {
    if objects.is_empty() {
        return Ok(());
    }

    let json_objects: Vec<serde_json::Value> = objects
        .iter()
        .map(|obj| {
            json!({
                "type": obj.object_type,
                "hash": obj.hash,
                "data": BASE64.encode(&obj.data),
                "encoding": WIRE_ENCODING,
            })
        })
        .collect();

    let body = BTreeMap::from([("objects", json_objects)]);
    if let Some(mut response) = creds.batch(origin, "batch-store", &body)? {
        std::io::copy(&mut response, &mut std::io::sink())?;
    } else {
        drop(body);
        for obj in objects {
            send_object(origin, &obj.object_type, &obj.hash, &obj.data, creds)?;
        }
        return Ok(());
    }

    Ok(())
}

// ============================================================
// BATCH OBJECTS: GET / DOWNLOAD OBJECTS
// ============================================================

#[derive(serde::Deserialize)]
struct FetchedObject {
    hash: String,
    #[serde(rename = "type")]
    object_type: String,
    data: String,
    #[serde(default)]
    encoding: Option<String>,
}

impl FetchedObject {
    fn bytes(&self) -> Result<Vec<u8>> {
        match self.encoding.as_deref() {
            None if crate::objects::hash_bytes(self.data.as_bytes()) == self.hash => {
                return Ok(self.data.as_bytes().to_vec());
            }
            None | Some(WIRE_ENCODING) => {}
            Some(other) => anyhow::bail!("Unsupported object encoding: {other}"),
        }
        let decoded = BASE64
            .decode(&self.data)
            .with_context(|| format!("Object {} from remote is not valid base64", self.hash))?;
        if crate::objects::hash_bytes(&decoded) == self.hash {
            return Ok(decoded);
        }

        anyhow::bail!(
            "Object {} from remote is corrupted (content does not match its hash)",
            self.hash
        );
    }
}

pub fn get_objects_batch(
    origin: &str,
    kind: &str,
    hashes: &[String],
    creds: &RemoteClient,
) -> Result<Vec<(String, Vec<u8>)>> {
    if hashes.is_empty() {
        return Ok(Vec::new());
    }

    let body = json!({
        "hashes": hashes
    });

    #[derive(serde::Deserialize)]
    struct Batch {
        objects: Vec<FetchedObject>,
    }
    let objects = match creds.batch(origin, "batch-get", &body)? {
        None => hashes
            .iter()
            .map(|hash| get_object(origin, hash, creds))
            .collect::<Result<_>>()?,
        Some(response) => {
            response
                .json::<Batch>()
                .context("Malformed object batch")?
                .objects
        }
    };
    verify_batch(kind, hashes, objects)
}

fn verify_batch(
    kind: &str,
    hashes: &[String],
    objects: Vec<FetchedObject>,
) -> Result<Vec<(String, Vec<u8>)>> {
    let mut missing: HashSet<_> = hashes.iter().map(String::as_str).collect();
    let mut verified = Vec::new();
    for obj in objects {
        if obj.object_type != kind || !missing.remove(obj.hash.as_str()) {
            anyhow::bail!(
                "Unexpected or duplicate {} object {}",
                obj.object_type,
                obj.hash
            );
        }
        let bytes = obj.bytes()?;
        verified.push((obj.hash, bytes));
    }
    if let Some(hash) = missing.into_iter().next() {
        anyhow::bail!("Incomplete remote batch: missing {kind} {hash}");
    }
    Ok(verified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    const PNG_START_BYTES: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x00, 0xFF, 0xFE, 0xC3, 0x28, 0x00];

    fn sha256_hex(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hex::encode(hasher.finalize())
    }

    fn fetched_object(hash: String, data: String, encoding: Option<&str>) -> FetchedObject {
        FetchedObject {
            hash,
            object_type: "blob".to_string(),
            data,
            encoding: encoding.map(|e| e.to_string()),
        }
    }

    #[test]
    fn decodes_base64_marked_binary_objects() {
        let hash = sha256_hex(PNG_START_BYTES);
        let obj = fetched_object(hash, BASE64.encode(PNG_START_BYTES), Some(WIRE_ENCODING));

        assert_eq!(obj.bytes().unwrap(), PNG_START_BYTES);
    }

    #[test]
    fn decodes_legacy_base64_from_dumb_store_servers() {
        let hash = sha256_hex(PNG_START_BYTES);
        let obj = fetched_object(hash, BASE64.encode(PNG_START_BYTES), None);

        assert_eq!(obj.bytes().unwrap(), PNG_START_BYTES);
    }

    #[test]
    fn passes_through_legacy_raw_utf8_objects() {
        let text = b"hello world".to_vec();
        let hash = sha256_hex(&text);
        let obj = fetched_object(hash, String::from_utf8(text.clone()).unwrap(), None);

        assert_eq!(obj.bytes().unwrap(), text);
    }

    #[test]
    fn rejects_objects_that_do_not_match_their_hash() {
        let obj = fetched_object(
            sha256_hex(PNG_START_BYTES),
            "totally unrelated content".to_string(),
            None,
        );

        assert!(obj.bytes().is_err());
    }

    #[test]
    fn rejects_invalid_base64_with_encoding_marker() {
        let obj = fetched_object(
            sha256_hex(PNG_START_BYTES),
            "!!! not base64 !!!".to_string(),
            Some(WIRE_ENCODING),
        );

        assert!(obj.bytes().is_err());
    }

    #[test]
    fn rejects_valid_marked_base64_with_wrong_content() {
        let obj = fetched_object(
            sha256_hex(b"expected"),
            BASE64.encode(b"other"),
            Some(WIRE_ENCODING),
        );
        assert!(obj.bytes().unwrap_err().to_string().contains("corrupted"));
    }

    #[test]
    fn requires_exact_typed_batch_membership() {
        let object = || fetched_object(sha256_hex(b"a"), "a".into(), None);
        let requested = [sha256_hex(b"a")];
        assert!(verify_batch("tree", &requested, vec![object()]).is_err());
        assert!(verify_batch("blob", &requested, vec![object(), object()]).is_err());
        assert!(verify_batch("blob", &[sha256_hex(b"b")], vec![object()]).is_err());
        assert!(verify_batch("blob", &requested, vec![]).is_err());
    }

    #[test]
    fn batch_payload_base64_round_trips_arbitrary_bytes() {
        let encoded = BASE64.encode(PNG_START_BYTES);
        let decoded = BASE64.decode(encoded.as_bytes()).unwrap();

        assert_eq!(decoded, PNG_START_BYTES);
    }
}
