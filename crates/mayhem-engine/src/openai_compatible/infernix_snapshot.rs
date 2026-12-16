//! Check the layout before opening a managed Infernix endpoint. The catalog
//! and launcher authenticate the contents independently of this header check.
use super::*;
use crate::{ArtifactFormat, ModelArtifact};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;

const MANIFEST: &[u8] =
    include_bytes!("../../../../catalog/drafts/qwen4-35b-a3b-infernix/snapshot-manifest.json");
const MODEL: &str = "rororova/Qwen4-35B-A3B-Uncensored";
const WEIGHTS: &[u8; 8] = b"NINFER\0\x03";
const NGRAM: &[u8; 12] = b"NINFERNG\x01\0\0\0";

#[derive(Deserialize)]
struct Manifest {
    files: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    path: String,
    size: u64,
}

pub(super) fn verify(
    runtime: &OpenAiCompatibleRuntimeBinding,
    artifact: &ModelArtifact,
) -> Result<()> {
    let manifest: Manifest = serde_json::from_slice(MANIFEST)?;
    if runtime.served_model != MODEL
        || runtime.snapshot_manifest_sha256 != format!("{:x}", Sha256::digest(MANIFEST))
        || runtime.model_snapshot_file_count as usize != manifest.files.len()
        || artifact.format != ArtifactFormat::OpenAiCompatibleModel
        || !fs::symlink_metadata(&artifact.path)?.is_dir()
    {
        return Err(invalid("Infernix requires its signed model snapshot"));
    }
    let mut primary = None;
    for entry in manifest.files {
        let path = artifact.path.join(entry.path);
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_file() || meta.len() != entry.size {
            return Err(invalid("Infernix snapshot differs from its manifest"));
        }
        let magic: &[u8] = match path.extension().and_then(OsStr::to_str) {
            Some("infernix") => {
                primary = Some(path.clone());
                WEIGHTS
            }
            Some("ngram") => NGRAM,
            _ => continue,
        };
        let mut header = [0; NGRAM.len()];
        fs::File::open(&path)?.read_exact(&mut header[..magic.len()])?;
        if &header[..magic.len()] != magic {
            return Err(invalid("Invalid Infernix model or n-gram header"));
        }
    }
    let primary = primary.ok_or_else(|| invalid("Infernix weights are missing"))?;
    if let Some(target) = &artifact.sha256_path {
        if artifact.sha256.is_none() || target != &primary {
            return Err(invalid("Expected the Infernix weights as the hash target"));
        }
    }
    if let Some(expected) = &artifact.sha256 {
        let actual = crate::file_sha256_hex(&primary)?;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(EngineError::ArtifactHashMismatch {
                path: primary,
                expected: expected.clone(),
                actual,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn managed_snapshot_loader_selects_the_signed_format() {
        let runtime: OpenAiCompatibleRuntimeBinding = serde_json::from_str(include_str!(
            "../../../../catalog/drafts/qwen4-35b-a3b-infernix/runtime-binding.bootstrap.json"
        ))
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut model = ModelArtifact::openai_compatible_model(root.path());
        let manifest: Manifest = serde_json::from_slice(MANIFEST).unwrap();
        assert!(verify_runtime_snapshot(&runtime, &model).is_err());
        let mut parts = vec![];
        for entry in manifest.files {
            let path = root.path().join(entry.path);
            let mut f = fs::File::create(&path).unwrap();
            let header: &[u8] = match path.extension().and_then(OsStr::to_str) {
                Some("infernix") => WEIGHTS,
                Some("ngram") => NGRAM,
                _ => &[],
            };
            f.write_all(header).unwrap();
            f.set_len(entry.size).unwrap();
            if !header.is_empty() {
                parts.push((path, header));
            }
        }
        assert_eq!(parts.len(), 2);
        verify_runtime_snapshot(&runtime, &model).unwrap();
        for (path, header) in parts {
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .write_all(b"!")
                .unwrap();
            assert!(verify_runtime_snapshot(&runtime, &model).is_err());
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .write_all(header)
                .unwrap();
        }
        let mut other = runtime.clone();
        other.snapshot_manifest_sha256.clear();
        assert!(verify_runtime_snapshot(&other, &model).is_err());
        other = runtime.clone();
        other.served_model.push('2');
        assert!(verify_runtime_snapshot(&other, &model).is_err());
        other.implementation = "vllm".into();
        assert!(verify_runtime_snapshot(&other, &model).is_err());
        model.sha256_path = Some(root.path().join("LICENSE"));
        model.sha256 = Some("0".repeat(64));
        assert!(verify_runtime_snapshot(&runtime, &model).is_err());
    }
}
