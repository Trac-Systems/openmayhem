#!/usr/bin/env python3
"""Assemble an additive Qwen4 native catalog using Core's existing evidence commands."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


MODEL_ID = "KitaniAI/Qwen4-35B-A3B-Uncensored"
ARTIFACT = "nvfp4"
RATE_SOURCE = "hauhaucs/qwen3.6-35b-a3b-uncensored"
MANIFEST_PATH = Path(__file__).with_name("snapshot-manifest.json")
MANIFEST_SHA256 = "3efe157eb8f06d5a597f94fe242a0d0955c0f8f681780b123951a69de4bc5adc"
RECIPE_PATH = "managed-runtime-recipe-v1.json"
RUNTIME_ID = "vllm-qwen4-gb10"
RUNTIME_BUILD = "0.1.dev26393+gf247de72b"
RUNTIME_REVISION = "f247de72ba79b767ef778ec3b8ae042f77f56c13"
IMAGE_DIGEST = "sha256:d835af2c76ac370346ada7d8e8e61152fbf0a401b03f7732be3039fb49951d67"
EXTENSION_FIELD = "model_extensions"


def load_json(path):
    with path.open(encoding="utf-8") as source:
        return json.load(source)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha256(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def mayhem_json(executable, *args):
    result = subprocess.run([executable, *map(str, args), "--json"],
                            capture_output=True, text=True, check=False)
    if result.returncode:
        raise ValueError(f"mayhem {' '.join(map(str, args[:2]))} failed:\n"
                         f"{result.stderr}{result.stdout}")
    report = json.loads(result.stdout)
    require(report.get("ok") is True, f"Core rejected {' '.join(map(str, args[:2]))}")
    return report


def check_snapshot(snapshot_dir, manifest):
    entries = list(snapshot_dir.rglob("*"))
    require(snapshot_dir.is_dir() and not snapshot_dir.is_symlink()
            and all(not path.is_symlink() and (path.is_file() or path.is_dir()) for path in entries),
            "snapshot must contain only regular files and directories")
    files = {path.relative_to(snapshot_dir).as_posix(): path for path in entries if path.is_file()}
    expected_directories = {parent.as_posix() for path in files for parent in Path(path).parents
                            if parent != Path(".")}
    require({path.relative_to(snapshot_dir).as_posix() for path in entries if path.is_dir()}
            == expected_directories, "snapshot has empty or unexpected directories")
    require(files.keys() == {row["path"] for row in manifest["files"]},
            "snapshot file set does not equal the pinned manifest")
    for row in manifest["files"]:
        path = files[row["path"]]
        require(path.stat().st_size == row["size"] and sha256(path) == row["sha256"],
                f"snapshot file does not match pinned bytes: {row['path']}")


def check_mirror(mirror, manifest, recipe):
    require(re.fullmatch(r"TracNetwork/[a-zA-Z0-9._-]+", mirror["id"]) is not None
            and re.fullmatch(r"[0-9a-f]{40}", mirror["sha"]) is not None,
            "mirror inventory must name a pinned TracNetwork Hugging Face revision")
    require(mirror["id"].casefold() != manifest["repo"].casefold(),
            "operator mirror must be a separate repository")
    entries = {item["rfilename"]: item for item in mirror["siblings"]}
    require(len(entries) == len(mirror["siblings"]), "mirror inventory contains duplicate paths")
    sidecar_rows = []
    for path, source in ((MANIFEST_PATH.name, MANIFEST_PATH), (RECIPE_PATH, recipe)):
        data = source.read_bytes()
        sidecar_rows.append({"path": path, "size": len(data), "sha256": hashlib.sha256(data).hexdigest(),
                             "hf_oid_kind": "git_blob_sha1",
                             "hf_oid": hashlib.sha1(f"blob {len(data)}\0".encode() + data).hexdigest()})
    for row in [*manifest["files"], *sidecar_rows]:
        observed = entries.get(row["path"], {})
        require(observed.get("size") == row["size"], f"mirror file size differs: {row['path']}")
        lfs = observed.get("lfs")
        if lfs:
            matches = lfs.get("sha256") == row["sha256"] and lfs.get("size") == row["size"]
        else:
            matches = row["hf_oid_kind"] == "git_blob_sha1" and observed.get("blobId") == row["hf_oid"]
        require(matches, f"mirror file digest differs: {row['path']}")


def check_overlap(evidence_path, model_id, context):
    evidence = load_json(evidence_path)
    require(evidence.get("schema") == 1 and evidence.get("pass") is True
            and evidence.get("model") == model_id and evidence.get("slots") == 2
            and evidence.get("context") == context and evidence.get("peak_concurrent") == 2,
            "context proof must pass on the same model with two occupied slots")
    reserve = evidence.get("required_available_bytes", 0)
    require(isinstance(reserve, int) and reserve > 0
            and evidence.get("minimum_available_bytes", 0) >= reserve and evidence.get("swap_out_pages") == 0,
            "context proof failed the memory reserve or swap check")
    results = evidence.get("results", [])
    require(isinstance(results, list) and len(results) == 2, "context proof requires two completions")
    hashes = set()
    for item in results:
        prompt = item.get("native_prompt_tokens")
        usage = item.get("usage", {})
        output = usage.get("completion_tokens", 0)
        digest = item.get("request_sha256", "")
        require(isinstance(prompt, int) and context - 160 <= prompt < context
                and usage.get("prompt_tokens") == prompt and 0 < output <= context - prompt
                and item.get("stream_done") is True and item.get("three_ordered_keys") is True
                and re.fullmatch(r"[a-f0-9]{64}", digest),
                "context proof lacks an intact near-limit completion or matching native accounting")
        hashes.add(digest)
    require(len(hashes) == 2, "context proof used identical inputs")


def artifact_metadata(mayhem, path):
    return mayhem_json(mayhem, "catalog", "artifact-metadata", "--artifact-path", path)["catalog_patch"]


def append_model_extension(raw_base, version, model, artifacts, extension):
    versions = extension.setdefault("versions", {})
    release = versions.setdefault(version, {"models": []})
    release["models"].append(model)
    for field, entries in artifacts.items():
        release.setdefault(field, {}).update(entries)
    block = json.dumps(extension, indent=2, ensure_ascii=False).replace("\n", "\n  ")
    # Replace only the extension value to preserve the original bytes of the base fields.
    raw = raw_base.decode("utf-8")
    decoder = json.JSONDecoder()
    whitespace = re.compile(r"[ \r\n\t]*")
    cursor = whitespace.match(raw).end() + 1
    while True:
        cursor = whitespace.match(raw, cursor).end()
        key, cursor = decoder.raw_decode(raw, cursor)
        cursor = whitespace.match(raw, cursor).end() + 1
        start = whitespace.match(raw, cursor).end()
        _, end = decoder.raw_decode(raw, start)
        if key == EXTENSION_FIELD:
            return (raw[:start] + block + raw[end:]).encode("utf-8")
        cursor = whitespace.match(raw, end).end()
        if raw[cursor] == "}":
            before_end = raw[:cursor].rstrip()
            suffix = raw[len(before_end):]
            return (before_end + f',\n  "{EXTENSION_FIELD}": ' + block + suffix).encode("utf-8")
        cursor += 1


def prepare(args, output):
    base = args.base / "models.json"
    base_canaries = args.base / "canaries"
    report = mayhem_json(args.mayhem, "catalog", "verify", "--catalog-path", base,
                         "--signature-path", args.base / "models.json.sig",
                         "--keys-dir", args.base / "keys", "--canaries-dir", base_canaries)
    require(re.fullmatch(r"[0-9a-f]{64}", args.base_hash) is not None
            and report["catalog_hash"] == args.base_hash,
            "the signed base does not match the operator's active catalog anchor hash")
    raw_base = base.read_bytes()
    catalog = json.loads(raw_base)
    extension = catalog.get(EXTENSION_FIELD, {"schema_version": 1})
    existing_models = [*catalog["models"],
                       *(model for group in extension.get("versions", {}).values() for model in group["models"])]
    require(all(model["model_id"].casefold() != MODEL_ID.casefold() for model in existing_models),
            f"active catalog already contains {MODEL_ID}")
    source_rate = next(model["price_ref_au"] for model in catalog["models"]
                       if model["model_id"] == RATE_SOURCE)
    require(source_rate == {"denom": "au_usd", "in_per_1k": "50000000000000", "out_per_1k": "350000000000000"},
            "baseline model reference differs from the approved initial Qwen4 rates")

    model = load_json(args.model_surface)
    require(not {"model_id", "tier", "model_class", "price_ref_au", "artifacts", "provenance",
                 "min_app_version"} & model.keys(),
            "model surface includes catalog-generated fields")
    require(not any(model["canary"].get(field) for field in ("fingerprints", "token_prefixes"))
            and not model["modality_assessment"].get("calibrated_fingerprints")
            and not model["modality_assessment"].get("resource_profiles")
            and not model["speciality_assessment"].get("calibrated"),
            "model surface must leave measured evidence to the Core calibration report")
    manifest_bytes = MANIFEST_PATH.read_bytes()
    require(hashlib.sha256(manifest_bytes).hexdigest() == MANIFEST_SHA256,
            "snapshot manifest differs from the exact Qwen4 source pin")
    manifest = json.loads(manifest_bytes)
    if args.mirror_plan:
        require(re.fullmatch(r"TracNetwork/[a-zA-Z0-9._-]+", args.mirror_plan),
                "mirror plan must target a TracNetwork repository")
        # For this unsigned local command plan only. The later calibration requires
        # an actual immutable HF commit, verified from the mirror after upload.
        mirror = {"kind": "huggingface", "repo": args.mirror_plan, "revision": "main",
                  "publisher_key": "huggingface-repo"}
    else:
        mirror_inventory = load_json(args.mirror_inventory)
        check_mirror(mirror_inventory, manifest, args.runtime_recipe)
        mirror = {"kind": "huggingface", "repo": mirror_inventory["id"],
                  "revision": mirror_inventory["sha"], "publisher_key": "huggingface-repo"}
    check_snapshot(args.snapshot_dir, manifest)
    upstream = {"kind": "huggingface", "repo": manifest["repo"],
                "revision": manifest["canonical_hf_revision"], "publisher_key": "huggingface-repo"}
    snapshot_digest = artifact_metadata(args.mayhem, args.snapshot_dir)
    root = snapshot_digest["artifact_root"]
    require(all(artifact["artifact_root"] != root for row in existing_models
                for artifact in row["artifacts"].values()), "snapshot root already belongs to an existing model")
    sidecars = {}
    for name, mirror_path, local_path in (
        ("snapshot_manifest", MANIFEST_PATH.name, MANIFEST_PATH),
        ("runtime_recipe", RECIPE_PATH, args.runtime_recipe),
    ):
        sidecars[name] = {"path": mirror_path, "source": mirror, **artifact_metadata(args.mayhem, local_path)}

    binding = load_json(args.runtime_binding)
    expected_runtime = {"lifecycle": "managed_or_verified_attach", "runtime_id": RUNTIME_ID, "implementation": "vllm",
                        "implementation_version": RUNTIME_BUILD, "runtime_revision": RUNTIME_REVISION,
                        "container_image_digest": IMAGE_DIGEST, "served_model": MODEL_ID, "native_context": 1048576, "served_context": 262144}
    require(all(binding.get(field) == value for field, value in expected_runtime.items())
            and "prefix_cache" in binding["capabilities"]
            and binding["server_info_checks"].get("/version") == RUNTIME_BUILD
            and binding["server_info_checks"].get("/kv_cache_dtype") == "fp8",
            "runtime binding must match the pinned managed GB10 build, prefix caching and FP8 KV checks")
    require(model["caps"]["ctx_max"] == binding["native_context"],
            "signed model context must match the checkpoint positional limit")
    recipe = load_json(args.runtime_recipe)
    require(binding["max_concurrent"] in (1, 2) and recipe["max_concurrent"] == binding["max_concurrent"],
            "the immutable runtime recipe and binding must agree on one or two slots")
    require(0 < args.default_output_tokens < binding["served_context"],
            "the default output limit must be positive and leave context for input")
    reasoning = next(descriptor for descriptor in model["adapter"]["specialities"]
                     if descriptor["name"] == "reasoning_effort")
    for level in reasoning["levels"]:
        require("default_max_output_tokens" not in level, "output default must come from operator input")
        level["default_max_output_tokens"] = args.default_output_tokens
    manifest_hash = sidecars["snapshot_manifest"]["source_sha256"]
    derived = {"snapshot_manifest_sidecar": "snapshot_manifest",
               "snapshot_manifest_sha256": manifest_hash,
               "runtime_recipe_sidecar": "runtime_recipe",
               "runtime_recipe_sha256": sidecars["runtime_recipe"]["source_sha256"],
               "model_snapshot_file_count": len(manifest["files"])}
    for field, value in derived.items():
        require(binding.get(field, value) == value, f"runtime binding disagrees with derived {field}")
    binding.update(derived)
    if args.calibration_draft:
        # Core can load this draft for calibration, but signing rejects the missing launch floor.
        model["requirements"].update(min_ram_gb=0, min_vram_gb_full_offload=0)
    else:
        model["requirements"].update(min_ram_gb=args.min_ram_gib, min_vram_gb_full_offload=args.min_vram_gib)
        model["min_app_version"] = args.min_app_version
        require(all(type(binding.get(field)) is int and binding[field] > 0 for field in
                    ("calibrated_peak_gpu_memory_bytes", "calibrated_peak_host_memory_bytes"))
                and bool(binding.get("memory_measurement_source")),
                "the launch draft requires retained GPU and host peak measurements")
        if binding["max_concurrent"] == 2:
            require(args.text_overlap_evidence and args.text_overlap_evidence.stat().st_size > 0,
                    "two-slot launch requires the reviewed overlapping text-request evidence file")
            check_overlap(args.text_overlap_evidence, MODEL_ID, binding["served_context"])
            overlap_hash = sha256(args.text_overlap_evidence)
            require(overlap_hash != sha256(args.canary_report),
                    "two-slot launch requires overlap evidence separate from the canary report")
            profiles = catalog.setdefault("generation_execution_profiles", {})
            require(root not in profiles, "a generation execution profile already uses the new root")
            profiles[root] = {"schema_version": 1, "engine": "openai-compatible",
                              "independent_dispatch": True, "max_concurrent": 2,
                              "request_modalities": [["text"]], "proof_sha256": overlap_hash}
        else:
            require(not args.text_overlap_evidence, "independent dispatch evidence requires a two-slot runtime")
    model.update(model_id=MODEL_ID, tier="launch", model_class="text-generation", price_ref_au=source_rate,
                 provenance={"source": upstream, "license": "apache-2.0",
                             "license_sha256": next(row["sha256"] for row in manifest["files"] if row["path"] == "LICENSE"),
                             "conversion": [{"tool": "huggingface_hub", "method": "immutable-byte-mirror:pinned-hf-snapshot-manifest",
                                             "input_sha256": manifest_hash, "output_sha256": manifest_hash}]},
                 artifacts={ARTIFACT: {"engine": "openai-compatible", "source": mirror,
                                       "upstream_source": upstream, "path": MANIFEST_PATH.name,
                                       "artifact_root": root, "artifact_root_kind": snapshot_digest["artifact_root_kind"],
                                       "source_sha256": manifest_hash, "weights_bytes": manifest["total_bytes"],
                                       "min_compute_cap": "12.1", "download_check": True,
                                       "openai_compatible": binding, "sidecars": sidecars}})
    if args.kv_cache_profile:
        profile = load_json(args.kv_cache_profile)
        require(profile["dtype"] == "fp8", "KV-cache profile must agree with the signed FP8 runtime check")
        model["artifacts"][ARTIFACT]["kv_cache"] = profile
    catalog["models"].append(model)
    with tempfile.TemporaryDirectory(prefix="mayhem-qwen4-catalog-") as temp_dir:
        scratch = Path(temp_dir)
        draft = scratch / "draft.json"
        draft.write_text(json.dumps(catalog, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        if args.mirror_plan:
            upload = args.artifact_base / "huggingface" / args.mirror_plan.replace("/", "_") / "main"
            require(upload.resolve() == upload.absolute(), "mirror upload root contains a symlink")
            sidecars_to_upload = {MANIFEST_PATH.name: MANIFEST_PATH, RECIPE_PATH: args.runtime_recipe}
            files_to_upload = {row["path"]: args.snapshot_dir / row["path"] for row in manifest["files"]}
            files_to_upload.update(sidecars_to_upload)
            entries = list(upload.rglob("*"))
            require(all(not entry.is_symlink() and (entry.is_dir() or entry.is_file()) for entry in entries)
                    and {entry.relative_to(upload).as_posix() for entry in entries if entry.is_file()}
                    == files_to_upload.keys(), "mirror upload must contain exactly the verified snapshot and two sidecars")
            for name, source in files_to_upload.items():
                target = upload / name
                require(target.is_file() and (target.samefile(source) or sha256(target) == sha256(source)),
                        f"mirror upload file differs from its verified input: {name}")
            shared = ["--catalog-path", draft, "--artifact-base", args.artifact_base,
                      "--model", MODEL_ID, "--artifact", ARTIFACT]
            stage = mayhem_json(args.mayhem, "catalog", "artifact-stage-plan", *shared)
            publish = mayhem_json(args.mayhem, "catalog", "artifact-publish-plan", *shared,
                                  "--report-dir", output.parent)
            # Retain only the commands usable outside this ephemeral catalog.
            require(len(publish["publish_commands"]) == 1, "expected exactly one artifact upload")
            entry = publish["publish_commands"][0]
            plan = {"upstream": upstream, "target_repo": args.mirror_plan,
                    "artifact_root": root, "snapshot_bytes": manifest["total_bytes"],
                    "staging_ok": stage["ok"], "upload_command": entry["upload_command"],
                    "revision_command": entry["revision_command"]}
            draft.write_text(json.dumps(plan, indent=2) + "\n", encoding="utf-8")
        if args.canary_report:
            canaries = scratch / "canaries"
            shutil.copytree(base_canaries, canaries)
            new_canary = f"{model['canary']['set_id']}.json"
            require(Path(new_canary).name == new_canary and args.canary_set.name == new_canary,
                    "canary input file name must match the new model's canary set ID")
            require(not (canaries / new_canary).exists(), "new canary set would overwrite an active canary")
            shutil.copyfile(args.canary_set, canaries / new_canary)
            calibrated = scratch / "calibrated.json"
            report = mayhem_json(args.mayhem, "catalog", "apply-canary-reports", "--catalog-path", draft,
                                 "--canaries-dir", canaries, "--report", args.canary_report,
                                 "--output", calibrated)
            require(report["applied_count"] == 1, "expected exactly one applied calibration report")
            result = load_json(calibrated)
            require(result["models"][:-1] == catalog["models"][:-1]
                    and result["models"][-1]["model_id"] == MODEL_ID
                    and {k: v for k, v in result.items() if k != "models"}
                    == {k: v for k, v in catalog.items() if k != "models"},
                    "calibration altered previously published catalog data")
            require(result["models"][-1]["canary"]["fingerprints"].get(ARTIFACT),
                    "calibration did not produce the new model's token fingerprint")
            profile = result.get("generation_execution_profiles", {}).get(root)
            dependent_maps = {"generation_execution_profiles": {root: profile}} if profile else {}
            draft.write_bytes(append_model_extension(raw_base, args.min_app_version,
                                                      result["models"][-1], dependent_maps, extension))
        # Publish one complete local file without replacing a concurrent output.
        with tempfile.NamedTemporaryFile(dir=output.parent) as staged, draft.open("rb") as source:
            shutil.copyfileobj(source, staged)
            staged.flush()
            os.link(staged.name, output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mayhem", default="mayhem", help="Core CLI with Hugging Face snapshot support")
    parser.add_argument("--base", required=True, type=Path, help="verified active catalog cache directory")
    parser.add_argument("--base-hash", required=True, help="BLAKE3 catalog_hash from the read-only ledger anchor")
    parser.add_argument("--snapshot-dir", required=True, type=Path, help="exact local snapshot from the pinned manifest")
    mirror = parser.add_mutually_exclusive_group(required=True)
    mirror.add_argument("--mirror-inventory", type=Path, help="pinned HF revision API JSON with blobs=true")
    mirror.add_argument("--mirror-plan", metavar="REPO", help="emit the Core upload plan for the verified local files")
    parser.add_argument("--artifact-base", type=Path, help="Core artifact-base containing the staged upload directory")
    parser.add_argument("--runtime-recipe", required=True, type=Path)
    parser.add_argument("--runtime-binding", required=True, type=Path, help="measured openai_compatible runtime object")
    parser.add_argument("--model-surface", required=True, type=Path, help="reviewed model capability and request contract fields")
    parser.add_argument("--min-app-version", help="first Core version with the required runtime and adapter")
    parser.add_argument("--min-ram-gib", type=int, help="qualified host RAM floor in GiB")
    parser.add_argument("--min-vram-gib", type=int, help="qualified GPU/unified RAM floor in GiB")
    parser.add_argument("--default-output-tokens", required=True, type=int, help="approved default when the caller omits its cap")
    parser.add_argument("--kv-cache-profile", type=Path, help="exact measured CatalogKvCacheProfile, if qualified")
    parser.add_argument("--text-overlap-evidence", type=Path, help="reviewed two-slot text overlap evidence")
    parser.add_argument("--canary-set", type=Path, help="new canary set JSON, required with --canary-report")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--calibration-draft", action="store_true", help="produce a draft for Core calibration")
    mode.add_argument("--canary-report", type=Path, help="actual Core calibration report for the new model")
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    if bool(args.artifact_base) != bool(args.mirror_plan) or (args.mirror_plan and not args.calibration_draft):
        parser.error("--mirror-plan requires --artifact-base and --calibration-draft")
    if args.canary_report and not (args.canary_set and args.min_app_version and (args.min_ram_gib or 0) > 0
                                 and (args.min_vram_gib or 0) > 0):
        parser.error("--canary-report requires --canary-set, --min-app-version, and positive hardware floors")
    if args.calibration_draft and any(value is not None for value in (
            args.min_app_version, args.min_ram_gib, args.min_vram_gib, args.text_overlap_evidence)):
        parser.error("launch version, measured floors and overlap evidence belong to --canary-report mode")
    if args.output.exists() or args.output.is_symlink():
        parser.error("--output must be a new path")
    try:
        prepare(args, args.output)
    except (KeyError, OSError, StopIteration, ValueError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
