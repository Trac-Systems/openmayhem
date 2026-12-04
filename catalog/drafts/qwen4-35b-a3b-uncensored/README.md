# Qwen4 35B-A3B Uncensored native catalog preparation

The native ID is `KitaniAI/Qwen4-35B-A3B-Uncensored` with artifact `nvfp4`. Retail discovery normalizes the model ID to `kitaniai/qwen4-35b-a3b-uncensored`. The upstream checkpoint is `kitaniai/Qwen4-35B-A3B-Uncensored-NVFP4@1f035c5491ca519bee0a4d1df515883cd082c9bc`. Its Apache 2.0 license is included in the pinned snapshot. [Upstream revision](https://huggingface.co/kitaniai/Qwen4-35B-A3B-Uncensored-NVFP4/tree/1f035c5491ca519bee0a4d1df515883cd082c9bc)

The [snapshot manifest](snapshot-manifest.json) binds 32 files and 46,920,509,618 payload bytes. Its SHA-256 is `3efe157eb8f06d5a597f94fe242a0d0955c0f8f681780b123951a69de4bc5adc`. The pinned upstream Git or LFS identity and downloaded SHA-256 agree for every non-weight file. The 11 weight hashes come from the upstream revision's LFS metadata. The catalog builder checks their local bytes and computes the Core BLAKE3 Merkle root over the complete directory. Retain the native tokenizer, compatible tokenizer and processor code at their original paths.

## Active catalog and build inputs

Use the approved Core version that includes the Qwen4 managed runtime and request controls. The source branch begins with Core v0.2.316 at `d584723ef7b31e7af8dc802ae22a61d45c626d63`. For provider bootstrap use the release installer with the approved version, source commit, detached manifest and signature, and independently trusted release public key. An API-only update still follows the existing website and MCP release baseline.

Run the read-only `mayhem models --rpc-url "$PEER_RPC" --home "$STAGING_HOME" --json` to retrieve `catalog/current`. The verified exact parent lives under `$STAGING_HOME/catalog-cache/<release.catalog_hash>/` with `models.json`, `models.json.sig`, `keys/`, and `canaries/`. The retained catalog v70 parent had BLAKE3 `9997cf03d488d9950863b791e15e4c3dca7edcb0bd501699691ed3fc2ebeefea`, 27 models and 30 artifacts. Refresh immediately before signing and regenerate the additive draft if the active hash changes.

The final builder places Qwen4 and its dependent artifact-root profiles in the signed `model_extensions` section keyed by its required Core release. Core v0.2.315 and v0.2.316 verify the release bytes while continuing to read the existing catalog rows. An extension-aware release reads compatible rows and keeps future ledger model IDs version-gated. The stored JSON remains the authority for release hashes and signatures. Upgrade the owned buyer gateways before opening the Qwen4 market so they resolve its signed request contract.

Stage the exact files in a clean snapshot directory. Place `snapshot-manifest.json` and the qualified `managed-runtime-recipe-v1.json` alongside the snapshot files in one pinned `TracNetwork` Hugging Face mirror revision. Retain the mirror response for `api/models/<repo>/revision/<commit>?blobs=true`. Keep the two catalog sidecars outside the local snapshot directory. The mirror keeps all snapshot paths byte-exact. The catalog `source` binds the mirror and `upstream_source` binds Kitani's immutable revision separately.

To prepare the first mirror through Core, place only the 32 verified payload files and the two sidecars under `$artifact_base/huggingface/TracNetwork_mayhem-catalog-KitaniAI-Qwen4-35B-A3B-Uncensored-NVFP4/main/`. Hard links from the clean snapshot avoid a second copy of the weights. Invoke the calibration-draft builder below with `--mirror-plan TracNetwork/mayhem-catalog-KitaniAI-Qwen4-35B-A3B-Uncensored-NVFP4 --artifact-base "$artifact_base"` in place of `--mirror-inventory` and give the plan a separate output filename. It checks the full upload inventory and emits Core's upload and revision commands. After upload, retrieve the immutable inventory and run the builder in its ordinary calibration mode.

Use the [two-slot recipe](managed-runtime-recipe-v1.json) and the [bootstrap binding](runtime-binding.bootstrap.json) for the first qualification run. The recipe commits to the source artifact and launch configuration. The binding's two sidecar digests come from the actual files. Choose the recipe before creating the pinned mirror revision so the calibration report binds the same revision and bytes that providers will fetch. Runtime peak values and the canary report are filled after the run. The signed model declares its checkpoint limit of 1,048,576 positions. The runtime binds 262,144 tokens per session on GB10, the actual vLLM `/version` (`0.1.dev26393+gf247de72b`), and the `/kv_cache_dtype` field (`fp8`) derived from the initialized cache metrics. Check one request and then two genuinely overlapping requests with the same runtime. A memory or determinism failure calls for a fresh single-slot recipe and a new calibration.

## Calibration and publication

After the mirror bytes are verified, set `active_base`, `active_hash`, `snapshot`, `mirror_inventory`, and `work` to the operator's verified inputs and working directory. From the Core checkout, prepare the first unsigned catalog with Python 3.11 or newer. The first draft uses zero launch floors so Core can load it for calibration and signing requires the later measured values.

```sh
draft=catalog/drafts/qwen4-35b-a3b-uncensored
canary_name=canary-qwen4-35b-a3b-uncensored-nvfp4-v1.json
mkdir -p "$work"
cp -R "$active_base/canaries" "$work/canaries"
cp "catalog/canaries/$canary_name" "$work/canaries/$canary_name"
python3 "$draft/prepare-catalog.py" --calibration-draft \
  --base "$active_base" --base-hash "$active_hash" \
  --snapshot-dir "$snapshot" --mirror-inventory "$mirror_inventory" \
  --runtime-recipe "$draft/managed-runtime-recipe-v1.json" \
  --runtime-binding "$draft/runtime-binding.bootstrap.json" \
  --model-surface "$draft/model-surface.json" --default-output-tokens 4096 \
  --output "$work/calibration-catalog.json"
mayhem catalog calibrate-canary --home "$work/calibration-home" \
  --catalog-path "$work/calibration-catalog.json" --canaries-dir "$work/canaries" \
  --model KitaniAI/Qwen4-35B-A3B-Uncensored --artifact nvfp4 \
  --artifact-path "$snapshot" \
  --artifact-sidecar "snapshot_manifest=$draft/snapshot-manifest.json" \
  --artifact-sidecar "runtime_recipe=$draft/managed-runtime-recipe-v1.json" \
  --ctx-size 262144 --memory-reserve '15%' --seed 41 \
  --report-output "$work/calibration-report.json" \
  --artifact-output-dir "$work/calibration-artifacts" --json
```

Retain speed and resource measurements, the ability to load from a fresh machine, all claimed API endpoint shapes and features, and real warm/cold prefix-cache behavior. Core writes output fingerprints, resource profiles and per-speciality evidence from the successful run. Concurrency requires an independent dispatch profile and overlap evidence.

| Native API | Input and qualification |
| --- | --- |
| `/v1/chat/completions` | Text and inline PNG/JPEG via `image_url.url`. A Mayhem inline `video` content part selects the same model's signed HF multimodal family. |
| `/v1/completions` | Text prompts and sampling, without the tool and media surfaces of the chat families. |
| `/v1/responses` | Text, reasoning controls, JSON and tools. The signed endpoint calibration covers a mixed `input_text` and inline `input_image` request. Use Chat or HF for video. |
| `/hf-inference/models/<model>` | Text, inline PNG/JPEG, and video using `type: "video"` with the nested `video` object and base64 MP4. |

Send inline H.264 in an MP4 container with `video.data` and `video.content_type`. Core inspects the MP4 sample tables for source-frame admission and calibration accounting. The pinned runtime chooses which frames to sample and reads timestamps from the clip. Qwen4 rejects `video.fps` and `video.num_frames` on this recipe.

Qualify `parallel_tool_calls` on Chat, Responses and HF multimodal with two distinct calls in one assistant turn and a separate `false` case that cannot accept more than one call. The native provider rejects JSON response format combined with automatic tool selection. For a video request that selects the HF family, pass `reasoning_effort` for the reasoning control. Qualify the `enable_thinking` alias on the Chat and Responses families. MTP requires a separate recipe and proof before offering it as an execution mode.

Copy the bootstrap binding with the retained GPU and host peaks and their measurement source. Run the builder again with the same artifact, recipe and mirror inventory, changing `--runtime-binding` to the measured binding. Use `--canary-report "$work/calibration-report.json" --canary-set "$work/canaries/$canary_name"` in place of `--calibration-draft`. Supply the qualified `--min-ram-gib` and `--min-vram-gib`, approved `--min-app-version`, and a fresh `--output`. For a two-slot launch, pass the separate retained `--text-overlap-evidence` file. Its SHA-256 binds the new artifact's text-only independent dispatch profile. The builder verifies the authenticated base and applies gate-checked Core evidence to the one new model. Verify the signed parent and compare its existing models, execution profiles, modes and attestation data before authorized offline `catalog sign`. Pass the exact active `--base-catalog-path` and `--base-signature-path`. Validate the detached signature, canary references and immutable source URLs with `catalog verify` before publication. Use the existing `admin publish-catalog`, `admin set-model-ref`, `admin register-enclave`, `admin open-room` and `admin set-price` flows under operator simulation, authorization and readback. `scripts/catalog-enclave-id.mjs` derives the canonical enclave ID from the admin public key, exact native model ID, directory root, sidecar roots and manifest hash. Start the qualified provider through normal native supervision and retain signed provider heartbeats and paid gateway receipts on the supported rails. Record the service inventory before and after maintenance. [Calibration requirements](../../../CALIBRATION.md) [Service lifecycle](../../../ops/SERVICE-LIFECYCLE.md)

Run the overlap proof on the isolated calibration engine once it is ready. Set `engine_port` to its loopback port and preserve each output file. The two-slot launch requires two distinct near-limit completions, matching native counts, an observed overlap, the host memory reserve and zero new swap-outs.

```sh
python3 scripts/qwen4-context-proof.py --port "$engine_port" --model KitaniAI/Qwen4-35B-A3B-Uncensored --slots 1 --output "$work/one-slot.json"
python3 scripts/qwen4-context-proof.py --port "$engine_port" --model KitaniAI/Qwen4-35B-A3B-Uncensored --slots 2 --output "$work/two-slot.json"
```

## Initial rates and retail screening

The confirmed Qwen3.6 35B Uncensored model reference and version-one price records at signed length 57,677,897 establish the starting schedules below. Set the model reference and Tier 1 rooms from [initial-rate-map.json](initial-rate-map.json). Use [initial-rate-map-t2.json](initial-rate-map-t2.json) for Tier 2 rooms. The reference has confirmed prices for `le8k`, `le32k`, `le128k`, and `le256k`. All four have the same starting rates within each tier. Qwen4 also has the `gt256k` bracket because its checkpoint declares 1,048,576 positions. Seed that bracket with the same per-tier schedule under the owner’s initial-price instruction. Spark29 can serve requests only within its qualified context and tier. Verify that a request exceeding 262,144 tokens cannot route to this provider.

| USD per million tokens | Input | Cached input | Output |
| --- | ---: | ---: | ---: |
| Model reference and Tier 1 | $0.05 | $0.0125 | $0.35 |
| Tier 2 | $0.075 | $0.01875 | $0.525 |

Set each room's initial native three-unit schedule with `admin set-price` under simulation and confirm the ledger value after activation. Market and retail adjustments are separate.

Retail API admission matches `screening.native.targets` by exact canonical API ID. Add `kitaniai/qwen4-35b-a3b-uncensored` to `native.targets` in the operator JSON file addressed by `SCREENING_CONFIG_PATH`, using the established target structure and a reviewed rationale. Preserve all prior targets and the active enforcement settings. Verify hot reload and the screening disposition of an ordinary request before retail activation. [Retail screening configuration](https://github.com/Trac-Systems/OpenMayhem_Landing/blob/7ebfa8a5401bd6eacc65bef52dabbe3223091dfa/apps/api/src/screening/screening-config.ts)
