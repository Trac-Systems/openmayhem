//! Header checks for the managed DeepSeek snapshots. Core separately
//! verifies the catalog Merkle root and the launcher's signed manifest.
use super::*;
use crate::{ArtifactFormat, ModelArtifact};
use std::fs;

pub(super) fn verify(
    runtime: &OpenAiCompatibleRuntimeBinding,
    artifact: &ModelArtifact,
) -> Result<()> {
    if runtime.implementation != "llama.cpp" {
        return verify_artifact(artifact);
    }
    let bytes = match runtime.served_model.as_str() {
        mayhem_proto::DEEPSEEK_V41_NATIVE_MODEL_ID => include_bytes!(
            "../../../../catalog/drafts/deepseek-v4.1-flash-1017-iq2-xxs/snapshot-manifest.json"
        ).as_slice(),
        mayhem_proto::DEEPSEEK_V41_1214_NATIVE_MODEL_ID => include_bytes!(
            "../../../../catalog/drafts/deepseek-v4.1-flash-1214-iq2-xxs/snapshot-manifest.json"
        ).as_slice(),
        _ => return verify_artifact(artifact),
    };
    use sha2::{Digest, Sha256};
    #[derive(Deserialize)]
    struct Manifest {
        files: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        path: String,
        size: u64,
    }
    let manifest: Manifest = serde_json::from_slice(bytes)?;
    if artifact.format != ArtifactFormat::OpenAiCompatibleModel
        || !fs::symlink_metadata(&artifact.path)?.file_type().is_dir()
        || runtime.snapshot_manifest_sha256 != format!("{:x}", Sha256::digest(bytes))
        || runtime.model_snapshot_file_count as usize != manifest.files.len()
    {
        return Err(invalid(
            "DeepSeek requires its signed GGUF snapshot directory",
        ));
    }
    let primary = artifact.path.join(&manifest.files[0].path);
    let hash_target = artifact.sha256_path.as_ref().unwrap_or(&primary);
    if !manifest
        .files
        .iter()
        .any(|entry| artifact.path.join(&entry.path) == *hash_target)
        || (artifact.sha256_path.is_some() && artifact.sha256.is_none())
    {
        return Err(invalid(
            "DeepSeek hash target must be an authenticated snapshot member",
        ));
    }
    for entry in manifest.files {
        let path = artifact.path.join(entry.path);
        let meta = fs::symlink_metadata(&path)?;
        if !meta.file_type().is_file() || meta.len() != entry.size {
            return Err(invalid(
                "DeepSeek GGUF snapshot member differs from the signed manifest",
            ));
        }
        let mut shard = ModelArtifact::gguf(&path);
        if &path == hash_target {
            shard.sha256.clone_from(&artifact.sha256);
        }
        verify_artifact(&shard)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn deepseek_managed_snapshot_verifies_headers_and_incomplete_layout() {
        check_deepseek_files(
            include_str!("../../../../catalog/drafts/deepseek-v4.1-flash-1017-iq2-xxs/runtime-binding.bootstrap.json"),
            include_str!("../../../../catalog/drafts/deepseek-v4.1-flash-1017-iq2-xxs/snapshot-manifest.json"),
        );
        check_deepseek_files(
            include_str!("../../../../catalog/drafts/deepseek-v4.1-flash-1214-iq2-xxs/runtime-binding.bootstrap.json"),
            include_str!("../../../../catalog/drafts/deepseek-v4.1-flash-1214-iq2-xxs/snapshot-manifest.json"),
        );
    }

    fn check_deepseek_files(binding: &str, snapshot: &str) {
        let runtime = serde_json::from_str(binding).unwrap();
        let manifest: Value = serde_json::from_str(snapshot).unwrap();
        let root = std::env::temp_dir().join(format!("deepseek-gguf-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        struct Clean(std::path::PathBuf);
        impl Drop for Clean {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Clean(root.clone());
        let artifact = ModelArtifact::openai_compatible_model(&root);
        assert!(verify(&runtime, &artifact).is_err());
        for entry in manifest["files"].as_array().unwrap() {
            let mut file = fs::File::create(root.join(entry["path"].as_str().unwrap())).unwrap();
            file.write_all(b"GGUF").unwrap();
            file.set_len(entry["size"].as_u64().unwrap()).unwrap();
        }
        verify(&runtime, &artifact).unwrap();
        let first = root.join(manifest["files"][0]["path"].as_str().unwrap());
        fs::OpenOptions::new()
            .write(true)
            .open(first)
            .unwrap()
            .write_all(b"bbbb")
            .unwrap();
        assert!(verify(&runtime, &artifact).is_err());
        let mut unrelated = runtime.clone();
        unrelated.served_model = "another-model".to_owned();
        assert!(verify(&unrelated, &artifact).is_err());
    }
}
