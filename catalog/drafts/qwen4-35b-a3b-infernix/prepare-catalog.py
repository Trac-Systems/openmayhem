#!/usr/bin/env python3
"""Assemble a Qwen4 native catalog using Core's existing evidence commands."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


MODEL_ID = "rororova/Qwen4-35B-A3B-Uncensored"
ARTIFACT = "q8all"
RATE_SOURCE = "hauhaucs/qwen3.6-35b-a3b-uncensored"
MANIFEST_PATH = Path(__file__).with_name("snapshot-manifest.json")
MANIFEST_SHA256 = "47352fe874e0086b9e410d989681922db0886e37b63cd87250e7ed777970abae"
RECIPE_PATH = "managed-runtime-recipe-v1.json"
RECIPE_SHA256 = "3b712487ae5d983355bf614adc436e506710056b8fb373895b5f79519c932d6d"
RUNTIME_ID = "infernix-qwen4-gb10"
RUNTIME_BUILD = "9891ac7-om1"
RUNTIME_REVISION = "9891ac7ecd30036d21deca74bb98f2d304a616be"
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


def check_mirror(mirror, manifest, recipe, server):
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
    engine = load_json(recipe)["server"]
    require(server.stat().st_size == engine["bytes"] and sha256(server) == engine["sha256"],
            "local server binary differs from the signed recipe")
    sidecar_rows.append({"path": "infernix-serve.bin", "size": engine["bytes"],
                         "sha256": engine["sha256"], "hf_oid_kind": "sha256"})
    for row in [*manifest["files"], *sidecar_rows]:
        observed = entries.get(row["path"], {})
        require(observed.get("size") == row["size"], f"mirror file size differs: {row['path']}")
        lfs = observed.get("lfs")
        if lfs:
            matches = lfs.get("sha256") == row["sha256"] and lfs.get("size") == row["size"]
        else:
            matches = row["hf_oid_kind"] == "git_blob_sha1" and observed.get("blobId") == row["hf_oid"]
        require(matches, f"mirror file digest differs: {row['path']}")


def artifact_metadata(mayhem, path):
    return mayhem_json(mayhem, "catalog", "artifact-metadata", "--artifact-path", path)["catalog_patch"]


def execution_profile(evidence, artifact_root, slots):
    """Only enable dispatch for the modalities exercised under actual overlap."""
    if slots == 1:
        require(evidence is None, "single-session calibration does not use a parallel profile")
        return None
    require(slots == 2 and evidence is not None, "missing two-session qualification evidence")
    record = load_json(evidence)
    require(record["schema"] == 1 and record["artifact_root"] == artifact_root
            and record["runtime_recipe_sha256"] == RECIPE_SHA256,
            "execution evidence is not bound to this artifact and recipe")
    full = record["full_context"]
    require(full["model"] == MODEL_ID and full["slots"] == slots and full["pass"] is True
            and full["context"] == 262144 and full["peak_concurrent"] == slots
            and full["minimum_available_bytes"] >= full["required_available_bytes"] > 0
            and full["swap_out_pages"] == 0 and len(full["results"]) == slots,
            "incomplete concurrent context or memory evidence")
    require(len({x["request_sha256"] for x in full["results"]}) == slots,
            "full-context probes must be distinct")
    for result in full["results"]:
        require(result["stream_done"] and result["three_ordered_keys"]
                and result["finish_reason"] in ("stop", "length")
                and result["usage"]["prompt_tokens"] == result["native_prompt_tokens"]
                and 262144 - 160 <= result["native_prompt_tokens"] <= 262144 - 128
                and 0 < result["usage"]["completion_tokens"] <= 128,
                "invalid concurrent generation or metering evidence")
    rows = record["overlap"]
    require(len(rows) == 4 and {(r["greedy"], r["prompt"]) for r in rows}
            == {(mode, index) for mode in (False, True) for index in range(2)},
            "missing greedy or seeded overlap tests")
    for row in rows:
        result = row["isolated"]
        require(row["peak"] == slots and row["passed"] is True
                and result == row["repeated"] == row["overlap"] and result["finish"] == "stop"
                and all(re.fullmatch(r"[a-f0-9]{64}", result[key]) for key in
                        ("answer_sha", "tokens_sha", "response_tokens_sha", "reasoning_sha")),
                "failed concurrent repeatability check")
    return {"schema_version": 1, "engine": "openai-compatible", "independent_dispatch": True,
            "max_concurrent": slots, "request_modalities": [["text"]], "proof_sha256": sha256(evidence)}


def append_model_extension(raw_base, version, model, extension, root, profile):
    versions = extension.setdefault("versions", {})
    release = versions.setdefault(version, {"models": []})
    release["models"].append(model)
    if profile:
        profiles = release.setdefault("generation_execution_profiles", {})
        require(root not in profiles, "execution profile already exists")
        profiles[root] = profile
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


def remove_predecessor(catalog):
    """Remove only the qualified predecessor from an in-memory working copy.

    Both binaries use the same weight root. Never leave two competing
    execution profiles or fingerprint sets for that root in a draft.
    """
    versions = catalog.get(EXTENSION_FIELD, {}).get("versions", {})
    old = versions.get("0.2.327", {})
    rows = old.get("models", [])
    matches = [row for row in rows if row["model_id"] == MODEL_ID]
    if not matches:
        return None
    require(len(matches) == 1, "ambiguous previous Qwen4 entry")
    previous = matches[0]
    artifacts = previous["artifacts"]
    require(set(artifacts) == {ARTIFACT}, "unexpected Qwen4 artifact set")
    artifact = artifacts[ARTIFACT]
    binding = artifact["openai_compatible"]
    root = artifact["artifact_root"]
    require(binding["implementation_version"] == "90a49a5-om1"
            and binding["runtime_recipe_sha256"] == "d0ede9cefa59e559ef0abc386dc6979555d5ffecd6f4e9c339e230f76601f82c"
            and binding["snapshot_manifest_sha256"] == MANIFEST_SHA256
            and binding["served_context"] == 262144 and binding["max_concurrent"] == 2,
            "unexpected predecessor runtime")
    profiles = old.get("generation_execution_profiles", {})
    require(root in profiles and profiles[root]["max_concurrent"] == 2,
            "missing predecessor dispatch proof")
    rows.remove(previous)
    del profiles[root]
    if not profiles:
        del old["generation_execution_profiles"]
    if old == {"models": []}:
        del versions["0.2.327"]
    return previous


def prepare(args, output):
    require(sha256(args.runtime_recipe) == RECIPE_SHA256,
            "Qwen4 requires the pinned Infernix GB10 runtime recipe")
    recipe = load_json(args.runtime_recipe)
    require(args.server.is_file() and not args.server.is_symlink() and recipe["server"]["bytes"] > 0
            and args.server.stat().st_size == recipe["server"]["bytes"]
            and sha256(args.server) == recipe["server"]["sha256"], "unverified Infernix executable")
    binding = load_json(args.runtime_binding)
    require(type(binding.get("max_concurrent")) is int and binding["max_concurrent"] == recipe["max_concurrent"]
            and binding.get("runtime_recipe_sha256", RECIPE_SHA256) == RECIPE_SHA256,
            "Qwen4 requires the exact slot count in the pinned Infernix recipe")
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
    previous = remove_predecessor(catalog)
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
        check_mirror(mirror_inventory, manifest, args.runtime_recipe, args.server)
        mirror = {"kind": "huggingface", "repo": mirror_inventory["id"],
                  "revision": mirror_inventory["sha"], "publisher_key": "huggingface-repo"}
    check_snapshot(args.snapshot_dir, manifest)
    upstream = {"kind": "huggingface", "repo": manifest["repo"],
                "revision": manifest["canonical_hf_revision"], "publisher_key": "huggingface-repo"}
    snapshot_digest = artifact_metadata(args.mayhem, args.snapshot_dir)
    root = snapshot_digest["artifact_root"]
    if previous:
        require(previous["artifacts"][ARTIFACT]["artifact_root"] == root
                and previous["price_ref_au"] == source_rate,
                "a runtime replacement cannot change the weights or price")
        if args.canary_report:
            require(args.min_app_version == "0.2.329", "wrong runtime release version")
    require(all(artifact["artifact_root"] != root for row in existing_models
                for artifact in row["artifacts"].values()), "snapshot root already belongs to an existing model")
    sidecars = {}
    for name, mirror_path, local_path in (
        ("snapshot_manifest", MANIFEST_PATH.name, MANIFEST_PATH),
        ("runtime_recipe", RECIPE_PATH, args.runtime_recipe),
        ("infernix_server", "infernix-serve.bin", args.server),
    ):
        sidecars[name] = {"path": mirror_path, "source": mirror, **artifact_metadata(args.mayhem, local_path)}

    expected_runtime = {"lifecycle": "managed_or_verified_attach", "runtime_id": RUNTIME_ID, "implementation": "infernix",
                        "implementation_version": RUNTIME_BUILD, "runtime_revision": RUNTIME_REVISION,
                        "container_image_digest": IMAGE_DIGEST, "served_model": MODEL_ID, "native_context": 1048576, "served_context": 262144}
    require(all(binding.get(field) == value for field, value in expected_runtime.items())
            and "prefix_cache" in binding["capabilities"]
            and binding["server_info_checks"].get("/version") == RUNTIME_BUILD
            and binding["server_info_checks"].get("/content_guard") is True
            and binding["server_info_checks"].get("/dry_configured") is True
            and binding["server_info_checks"].get("/kv_cache_dtype") == "int8",
            "runtime binding must match the pinned managed GB10 build, prefix caching and INT8 KV checks")
    require(model["caps"]["ctx_max"] == binding["native_context"],
            "signed model context must match the checkpoint positional limit")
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
        require(profile["dtype"] == "int8" and profile["bits"] == 8, "KV-cache profile must agree with the signed INT8 runtime check")
        model["artifacts"][ARTIFACT]["kv_cache"] = profile
    catalog["models"].append(model)
    dispatch = None
    if args.canary_report or args.execution_proof:
        dispatch = execution_profile(args.execution_proof, root, binding["max_concurrent"])
        if dispatch:
            profiles = catalog.setdefault("generation_execution_profiles", {})
            require(root not in profiles, "duplicate execution profile")
            profiles[root] = dispatch
    with tempfile.TemporaryDirectory(prefix="mayhem-qwen4-catalog-") as temp_dir:
        scratch = Path(temp_dir)
        draft = scratch / "draft.json"
        draft.write_text(json.dumps(catalog, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        if args.mirror_plan:
            upload = args.artifact_base / "huggingface" / args.mirror_plan.replace("/", "_") / "main"
            require(upload.resolve() == upload.absolute(), "mirror upload root contains a symlink")
            sidecars_to_upload = {MANIFEST_PATH.name: MANIFEST_PATH, RECIPE_PATH: args.runtime_recipe,
                                  "infernix-serve.bin": args.server}
            files_to_upload = {row["path"]: args.snapshot_dir / row["path"] for row in manifest["files"]}
            files_to_upload.update(sidecars_to_upload)
            entries = list(upload.rglob("*"))
            require(all(not entry.is_symlink() and (entry.is_dir() or entry.is_file()) for entry in entries)
                    and {entry.relative_to(upload).as_posix() for entry in entries if entry.is_file()}
                    == files_to_upload.keys(), "mirror upload must contain exactly the verified snapshot and three sidecars")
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
            require([row["model_id"] for row in result["models"]]
                    == [row["model_id"] for row in catalog["models"]],
                    "calibration returned a different model list")
            calibrated_model = result["models"][-1]
            require(calibrated_model["canary"]["fingerprints"].get(ARTIFACT),
                    "calibration did not produce the new model's token fingerprint")
            # Core serializes numeric response limits through f64. Never copy those
            # round-tripped incumbent rows into a release. Apply only the new entry
            # and compare the actual publishable document with its signed parent.
            published = append_model_extension(raw_base, args.min_app_version, calibrated_model, extension, root, dispatch)
            check = json.loads(published)
            group = check[EXTENSION_FIELD]["versions"][args.min_app_version]["models"]
            require(group.pop() == calibrated_model, "calibration extension is missing the new model")
            if dispatch:
                release = check[EXTENSION_FIELD]["versions"][args.min_app_version]
                profiles = release["generation_execution_profiles"]
                require(profiles.pop(root) == dispatch, "execution proof differs from the qualified profile")
                if not profiles:
                    del release["generation_execution_profiles"]
            parent = json.loads(raw_base)
            require(remove_predecessor(parent) == previous, "predecessor changed during assembly")
            old_extension = parent.get(EXTENSION_FIELD, {})
            if args.min_app_version not in old_extension.get("versions", {}):
                require(check[EXTENSION_FIELD]["versions"].pop(args.min_app_version) == {"models": []},
                        "unexpected release extension fields")
            if EXTENSION_FIELD not in parent:
                require(check.pop(EXTENSION_FIELD) == {"schema_version": 1, "versions": {}},
                        "unexpected catalog extension fields")
            require(check == parent, "release altered previously published catalog data")
            draft.write_bytes(published)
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
    parser.add_argument("--execution-proof", type=Path, help="hardware evidence for signed concurrent dispatch")
    parser.add_argument("--server", required=True, type=Path, help="reviewed Infernix executable")
    parser.add_argument("--runtime-recipe", required=True, type=Path)
    parser.add_argument("--runtime-binding", required=True, type=Path, help="measured openai_compatible runtime object")
    parser.add_argument("--model-surface", required=True, type=Path, help="reviewed model capability and request contract fields")
    parser.add_argument("--min-app-version", help="first Core version with the required runtime and adapter")
    parser.add_argument("--min-ram-gib", type=int, help="qualified host RAM floor in GiB")
    parser.add_argument("--min-vram-gib", type=int, help="qualified GPU/unified RAM floor in GiB")
    parser.add_argument("--default-output-tokens", required=True, type=int, help="approved default when the caller omits its cap")
    parser.add_argument("--kv-cache-profile", type=Path, help="exact measured CatalogKvCacheProfile, if qualified")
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
            args.min_app_version, args.min_ram_gib, args.min_vram_gib)):
        parser.error("launch version and measured floors belong to --canary-report mode")
    if args.output.exists() or args.output.is_symlink():
        parser.error("--output must be a new path")
    try:
        prepare(args, args.output)
    except (KeyError, OSError, StopIteration, ValueError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
