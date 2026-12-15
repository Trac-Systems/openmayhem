#!/usr/bin/env python3
"""Verify local DeepSeek artifacts or assemble an unsigned additive catalog.

Stage-only checks the snapshot and sidecars without pricing inputs. Calibration
uses the operator's original price reference and three-unit rate map. Final also
requires an approval record, its independently confirmed SHA-256, measured
runtime memory and a Core canary report at the full served context.

The approval record is JSON with schema_version=1, model_id, artifact,
price_ref_au (including rate_map), and a nonempty approval_reference identifying
the retained operator decision. The builder matches the supplied digest and
exact schedule before emitting an unsigned catalog.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import tempfile


DRAFT = Path(__file__).resolve().parent
if globals().get("CHECKPOINT") == "1214":
    DRAFT = DRAFT.parent / "deepseek-v4.1-flash-1214-iq2-xxs"
CATALOG = DRAFT.parents[1]
# These helpers do not depend on Qwen4's runtime, prices, or draft lifecycle.
SHARED = runpy.run_path(str(DRAFT.parent / "qwen4-35b-a3b-uncensored" / "prepare-catalog.py"))
require = SHARED["require"]
sha256 = SHARED["sha256"]
check_snapshot = SHARED["check_snapshot"]
mayhem_json = SHARED["mayhem_json"]
artifact_metadata = SHARED["artifact_metadata"]

MODEL_ID = "deepseek-ai/DeepSeek-V4.1-Flash-1017"
ARTIFACT = "iq2-xxs"
ENGINE = "openai-compatible"
CANARY_ID = "canary-deepseek-v41-flash-1017-iq2-xxs-v1"
EXTENSION = SHARED["EXTENSION_FIELD"]
RELEASE_KEY_ID = "mayhem-catalog-tracnetwork-v1"
MANIFEST_PATH = DRAFT / "snapshot-manifest.json"
MANIFEST_SHA256 = "1e046e8876f9c9092cbba0eb78093bd7d193c6df4100d67417a19c203f5c97c0"
RECIPE_PATH = DRAFT / "managed-runtime-recipe-v1.json"
RECIPE_SHA256 = "495bf089d8f4b34602d417193f99dbd783f72c576358441cb0620e3a3e8f8eb6"
BINDING_PATH = DRAFT / "runtime-binding.bootstrap.json"
BINDING_SHA256 = "0b62bad70216dc68ceb5372cf3b94465112095580befd00792c7887542886712"
SERVER_LIBRARY_PATH = "libllama-server-impl.so"
SERVER_LIBRARY_SHA256 = "0c46be987b08e428c81ec1253c4ef573f70e206df2f756bedc1b61f9b9a32a94"
SERVER_LIBRARY_BYTES = 5_004_576
INFERENCE_LIBRARY_SHA256 = "0ea64771f2fe8c3ca37b166654930ca2eb9c0cf80a003616db847e2fa214b3e6"
INFERENCE_LIBRARY_BYTES = 6_301_096
SERVER_LICENSE = "LICENSE.llama.cpp"
SERVER_LICENSE_SHA256 = "94f29bbed6a22c35b992c5c6ebf0e7c92f13b836b90f36f461c9cf2f0f1d010d"
CREATOR_REVISION = "08c8657f02291e11b6f6b63e0e16014f8e748518"
FIRST_DEEPSEEK_VERSION = (0, 2, 318)  # Released Core 0.2.317 predates the runtime.
if DRAFT.name == "deepseek-v4.1-flash-1214-iq2-xxs":
    MODEL_ID = "deepseek-ai/DeepSeek-V4.1-Flash-1214"
    CANARY_ID = "canary-deepseek-v41-flash-1214-iq2-xxs-v1"
    MANIFEST_SHA256 = "8b73a426d0390428212c104520b752dce9f114018d0af5726fff0177831651b5"
    RECIPE_SHA256 = "3a975d7c57f413c44bf6f3b2fc79c26fd987abffe3d5949529ce7ced39153efe"
    BINDING_SHA256 = "137a3d58277114335c8c1d0d6ae452ad23c6a4bbc6d7bc7b87ba98c91d8628be"
    CREATOR_REVISION = "1589ebaad349c28fa53ee02584ff0b48c1728522"
    FIRST_DEEPSEEK_VERSION = (0, 2, 320)
GIB = 1024**3
RTX_MEMORY_BYTES = 97_887 * 1024**2
GPU_PEAK = "calibrated_peak_gpu_memory_bytes"
HOST_PEAK = "calibrated_peak_host_memory_bytes"
MEMORY_SOURCE = "memory_measurement_source"
MEMORY_FIELDS = {GPU_PEAK, HOST_PEAK, MEMORY_SOURCE}


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, f"duplicate JSON field {key!r}")
        result[key] = value
    return result


def invalid_constant(value):
    raise ValueError(f"invalid JSON number {value}")


def decode(data):
    return json.loads(data, object_pairs_hook=unique_object, parse_constant=invalid_constant)


def read_json(path):
    return decode(path.read_bytes())


def encode(value, **kwargs):
    return json.dumps(value, ensure_ascii=False, allow_nan=False, **kwargs)


def hex_digest(value, width=64):
    return isinstance(value, str) and re.fullmatch(rf"[0-9a-f]{{{width}}}", value) is not None


def pinned_file(path, digest, size=None):
    require(path.is_file() and not path.is_symlink(), f"expected a regular file: {path}")
    require(size is None or path.stat().st_size == size, f"wrong byte length: {path}")
    require(sha256(path) == digest, f"SHA-256 differs from the expected bytes: {path}")


def hf_source(repo, revision):
    return {"kind": "huggingface", "repo": repo, "revision": revision,
            "publisher_key": "huggingface-repo"}


def verified_parent(args, scratch):
    # Verify a private copy and extend those same bytes, even if the cache changes.
    base = scratch / "models.json"
    signature = scratch / "models.json.sig"
    raw_base = (args.base / base.name).read_bytes()
    base.write_bytes(raw_base)
    signature.write_bytes((args.base / signature.name).read_bytes())
    require(read_json(signature)["key_id"] == RELEASE_KEY_ID,
            "parent must be signed by the released catalog authority")
    report = mayhem_json(args.mayhem, "catalog", "verify", "--catalog-path", base,
                         "--signature-path", signature, "--keys-dir", CATALOG / "keys",
                         "--canaries-dir", args.base / "canaries")
    require(report["catalog_hash"] == args.base_hash,
            "verified parent does not match the supplied released catalog hash")
    parent = decode(raw_base)
    extension = parent.get(EXTENSION, {}).get("versions", {})
    models = [*parent["models"], *(model for group in extension.values() for model in group["models"])]
    require(all(model["model_id"].casefold() != MODEL_ID.casefold() for model in models),
            f"signed parent already contains {MODEL_ID}")
    return raw_base, parent, models


def verified_binding(args, recipe, manifest):
    pinned_file(BINDING_PATH, BINDING_SHA256)
    expected = read_json(BINDING_PATH)
    binding = read_json(args.runtime_binding or BINDING_PATH)
    measured = {name: binding[name] for name in MEMORY_FIELDS if name in binding}
    identity = {name: value for name, value in binding.items() if name not in MEMORY_FIELDS}
    require(encode(identity, sort_keys=True) == encode(expected, sort_keys=True),
            "runtime binding differs from the pinned single-slot RTX identity or preflight")
    artifact = recipe["artifact"]
    require(artifact == {"repo": manifest["repo"], "revision": manifest["canonical_hf_revision"],
                         "snapshot_manifest_sidecar": "snapshot_manifest",
                         "snapshot_manifest_sha256": MANIFEST_SHA256,
                         "file_count": len(manifest["files"]), "total_bytes": manifest["total_bytes"]}
            and binding["snapshot_manifest_sidecar"] == artifact["snapshot_manifest_sidecar"]
            and binding["snapshot_manifest_sha256"] == artifact["snapshot_manifest_sha256"]
            and binding["model_snapshot_file_count"] == artifact["file_count"]
            and binding["runtime_recipe_sidecar"] == "runtime_recipe"
            and binding["runtime_recipe_sha256"] == RECIPE_SHA256,
            "signed recipe, runtime binding and snapshot manifest disagree")
    if args.final or measured:
        require(measured.keys() == MEMORY_FIELDS and all(
            type(measured[name]) is int and 0 < measured[name] <= limit
            for name, limit in ((GPU_PEAK, RTX_MEMORY_BYTES), (HOST_PEAK, recipe["memory_bytes"]))
        ) and isinstance(measured[MEMORY_SOURCE], str)
                and measured[MEMORY_SOURCE].strip() and len(measured[MEMORY_SOURCE]) <= 1024,
                "runtime binding requires measured GPU and host peaks within the RTX recipe and their evidence source")
    if args.final:
        require(args.min_ram_gib * GIB >= max(recipe["memory_bytes"], measured[HOST_PEAK])
                and args.min_vram_gib * GIB >= measured[GPU_PEAK],
                "qualified RAM and VRAM floors must cover the runtime envelope and measured peaks")
    return binding


def sidecar_metadata(args, manifest, recipe):
    require(hex_digest(args.license_sha256), "--license-sha256 must be the pinned creator LICENSE SHA-256")
    inputs = {
        "snapshot_manifest": (MANIFEST_PATH.name, MANIFEST_PATH, MANIFEST_SHA256),
        "runtime_recipe": (RECIPE_PATH.name, args.runtime_recipe, RECIPE_SHA256),
        "server_library": (SERVER_LIBRARY_PATH, args.server_library, recipe["server_library_sha256"]),
        "inference_library": ("libllama.so.1.1.1", args.inference_library, recipe["inference_library_sha256"]),
        "license": ("LICENSE", args.license, args.license_sha256),
        "server_license": (SERVER_LICENSE, args.server_license, SERVER_LICENSE_SHA256),
    }
    pinned_file(args.server_library, SERVER_LIBRARY_SHA256, SERVER_LIBRARY_BYTES)
    pinned_file(args.inference_library, INFERENCE_LIBRARY_SHA256, INFERENCE_LIBRARY_BYTES)
    pinned_file(args.license, args.license_sha256)
    license_text = " ".join(args.license.read_text(encoding="utf-8").split())
    require("Permission is hereby granted, free of charge" in license_text
            and 'THE SOFTWARE IS PROVIDED "AS IS"' in license_text,
            "LICENSE must contain the pinned upstream MIT grant and disclaimer")
    sidecars = {}
    rows = list(manifest["files"])
    local_inputs = {row["path"]: args.snapshot_dir / row["path"] for row in rows}
    for name, (path, source, digest) in inputs.items():
        data = source.read_bytes()
        metadata = artifact_metadata(args.mayhem, source)
        require(hashlib.sha256(data).hexdigest() == digest and metadata["source_sha256"] == digest
                and metadata["weights_bytes"] == len(data), f"Core metadata differs for sidecar {name}")
        sidecars[name] = {"path": path, **root_metadata(metadata), "source_sha256": digest,
                          "weights_bytes": len(data)}
        rows.append({"path": path, "size": len(data), "sha256": digest,
                     "hf_oid_kind": "git_blob_sha1",
                     "hf_oid": hashlib.sha1(f"blob {len(data)}\0".encode() + data).hexdigest()})
        local_inputs[path] = source
    sidecars["license"]["upstream_source"] = hf_source(MODEL_ID, CREATOR_REVISION)
    return sidecars, rows, local_inputs


def root_metadata(metadata):
    require(metadata["artifact_root_kind"] == "blake3_merkle_v1" and hex_digest(metadata["artifact_root"]),
            "Core did not return a BLAKE3 Merkle root")
    return {field: metadata[field] for field in ("artifact_root_kind", "artifact_root")}


def snapshot_metadata(args, manifest):
    paths = [args.snapshot_dir, *(args.snapshot_dir / row["path"] for row in manifest["files"])]

    def stamps():
        return [(info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)
                for info in (path.lstat() for path in paths)]

    verified = stamps()
    check_snapshot(args.snapshot_dir, manifest)
    metadata = root_metadata(artifact_metadata(args.mayhem, args.snapshot_dir))
    require(stamps() == verified, "snapshot changed while Core computed its Merkle root")
    return metadata


def check_mirror(path, rows):
    inventory = read_json(path)
    repo, revision = inventory["id"], inventory["sha"]
    require(re.fullmatch(r"TracNetwork/[a-zA-Z0-9._-]+", repo) and hex_digest(revision, 40),
            "mirror inventory must name a pinned TracNetwork Hugging Face revision")
    observed = {item["rfilename"]: item for item in inventory["siblings"]}
    expected = {row["path"] for row in rows}
    require(len(observed) == len(inventory["siblings"]) and expected <= observed.keys()
            and observed.keys() - expected <= {".gitattributes", "README.md"},
            "mirror inventory must contain the exact snapshot and its signed sidecars")
    for row in rows:
        entry = observed[row["path"]]
        require(type(entry.get("size")) is int and entry["size"] == row["size"],
                f"mirror file size differs: {row['path']}")
        lfs = entry.get("lfs")
        if lfs is not None:
            matches = lfs.get("sha256") == row["sha256"] and lfs.get("size") == row["size"]
        else:
            matches = row["hf_oid_kind"] == "git_blob_sha1" and entry.get("blobId") == row["hf_oid"]
        require(matches, f"mirror file digest differs: {row['path']}")
    return hf_source(repo, revision)


def check_staged_upload(upload, inputs, rows):
    require(upload.is_dir() and upload.resolve() == upload.absolute(),
            "staged upload directory must exist without symlinks below the artifact base")
    entries = list(upload.iterdir())
    require({entry.name for entry in entries} == inputs.keys()
            and all(entry.is_file() and not entry.is_symlink() for entry in entries),
            "staged upload must contain exactly the snapshot files and their signed sidecars")
    for row in rows:
        target = upload / row["path"]
        require(target.stat().st_size == row["size"]
                and (target.samefile(inputs[row["path"]]) or sha256(target) == row["sha256"]),
                f"staged upload bytes differ: {row['path']}")


def money(value, minimum=1):
    require(isinstance(value, str) and re.fullmatch(r"0|[1-9][0-9]{0,38}", value)
            and minimum <= int(value) < 2**128,
            "atomic USD rates must be canonical decimal u128 strings")
    return int(value)


def original_prices(args):
    price = read_json(args.price_ref)
    rate_map = read_json(args.rate_map)
    require(price.keys() <= {"denom", "in_per_1k", "out_per_1k", "per_req_au", "min_session_au"}
            and price["denom"] == "au_usd", "--price-ref must be the original au_usd price reference")
    token_prices = {unit: money(price[field]) for unit, field in
                    (("input_token", "in_per_1k"), ("output_token", "out_per_1k"))}
    for field in ("per_req_au", "min_session_au"):
        if field in price:
            money(price[field], minimum=0)
    require(isinstance(rate_map, list) and len(rate_map) == 3
            and {row["unit"] for row in rate_map} == {*token_prices, "cached_input_token"},
            "--rate-map must explicitly price input, cached input, and output tokens")
    for row in rate_map:
        require(row.keys() == {"unit", "per_unit_au", "granularity"}
                and type(row["granularity"]) is int and 0 < row["granularity"] < 2**64,
                "rate map entries require a unit, decimal amount, and positive granularity")
        amount = money(row["per_unit_au"])
        if row["unit"] in token_prices:
            require(amount * 1000 == token_prices[row["unit"]] * row["granularity"],
                    f"original price reference and rate map disagree for {row['unit']}")
    price["rate_map"] = rate_map
    if args.final:
        raw_approval = args.approval.read_bytes()
        require(hashlib.sha256(raw_approval).hexdigest() == args.approval_sha256,
                "commercial approval differs from the independently confirmed approval digest")
        approval = decode(raw_approval)
        reference = approval.pop("approval_reference")
        require(isinstance(reference, str) and reference.strip()
                and encode(approval, sort_keys=True) == encode({"schema_version": 1, "model_id": MODEL_ID,
                    "artifact": ARTIFACT, "price_ref_au": price}, sort_keys=True),
                "commercial approval must identify the decision and match the exact original schedule")
    return price


EVIDENCE_FIELDS = {
    "canary": {"fingerprints", "token_prefixes"},
    "modality_assessment": {"calibrated_fingerprints", "resource_profiles"},
    "speciality_assessment": {"calibrated"},
}


def model_row(args, binding, artifact, price):
    model = read_json(args.model_surface)
    require(model.keys() == {"family", "params_b", "caps", "requirements", "adapter", "sampling",
                             "canary", "modality_assessment", "speciality_assessment"},
            "model surface must supply reviewed capability fields only")
    require(all(not model[section].get(field) for section, fields in EVIDENCE_FIELDS.items()
                for field in fields), "measured model evidence must come from Core calibration")
    adapter, caps, canary = model["adapter"], model["caps"], model["canary"]
    modalities = set(adapter["modality_set"])
    require(adapter["chat_template_id"] == "deepseek-v4.1"
            and adapter["tool_call_strategy"] == "openai_tool_calls"
            and {"text", "image"} <= modalities <= {"text", "image", "video"}
            and modalities == set(model["modality_assessment"]["detected"])
            and caps["ctx_max"] == binding["native_context"]
            and all(caps.get(flag) is True for flag in ("tools", "json", "vision"))
            and model["sampling"].get("temperature") == model["sampling"].get("top_p") == 1.0,
            "model surface differs from the native DeepSeek input, sampling, or context contract")
    require(canary["set_id"] == CANARY_ID and canary["verification_method"] == "token_fingerprint"
            and not any(canary.get(field) for field in (
                "perceptual_hashes", "embedding_vectors", "transcripts", "audio_fingerprints",
                "video_fingerprints", "decision_fingerprints")),
            "model surface must use the DeepSeek token-fingerprint canary without authored evidence")
    require(0 < args.default_output_tokens < binding["served_context"],
            "approved output cap must be positive and leave room for input")
    reasoning = next((descriptor for descriptor in adapter["specialities"]
                      if descriptor["name"] == "reasoning_effort"), None)
    require(reasoning and reasoning["levels"], "model surface must declare DeepSeek reasoning effort")
    for level in reasoning["levels"]:
        require("default_max_output_tokens" not in level, "output default must come from operator input")
        level["default_max_output_tokens"] = args.default_output_tokens
    requirements = model["requirements"]
    require(requirements.keys() <= {"backends", "cpu_flags"} and requirements["backends"] == [ENGINE],
            "DeepSeek requirements must name the managed backend and leave floors to the builder")
    requirements.update(min_ram_gb=args.min_ram_gib or 0, min_vram_gb_full_offload=args.min_vram_gib or 0)
    model.update(model_id=MODEL_ID, tier="launch", model_class="text-generation", price_ref_au=price,
                 provenance={"source": artifact["upstream_source"], "license": "mit",
                             "license_sha256": artifact["sidecars"]["license"]["source_sha256"],
                             "conversion": [{"tool": "huggingface_hub",
                                             "method": "immutable-byte-mirror:pinned-hf-snapshot-manifest",
                                             "input_sha256": MANIFEST_SHA256, "output_sha256": MANIFEST_SHA256}]},
                 artifacts={ARTIFACT: artifact})
    if args.final:
        model["min_app_version"] = args.min_app_version
    return model


def object_value_start(source, start, field):
    """Find one member in an already parsed JSON object without serializing it."""
    skip = re.compile(r"[ \r\n\t]*").match
    read = json.JSONDecoder().raw_decode
    index = skip(source, start + 1).end()
    while source[index] != "}":
        key, index = read(source, index)
        value_start = skip(source, skip(source, index).end() + 1).end()
        if key == field:
            return value_start
        _, end = read(source, value_start)
        index = skip(source, end).end()
        if source[index] == ",":
            index = skip(source, index + 1).end()
    raise ValueError(f"missing parent catalog field {field}")


def append_model(raw_base, parent, model, version=None):
    source = raw_base.decode("utf-8")
    index = len(source) - len(source.lstrip())
    encoded = encode(model, indent=2)
    container = parent
    if version is None:
        key = "models"
        index = object_value_start(source, index, key)
        container = parent[key]
    elif EXTENSION not in parent:
        extension = {"schema_version": 1, "versions": {version: {"models": [model]}}}
        encoded = f'"{EXTENSION}": ' + encode(extension, indent=2)
    else:
        extension = parent[EXTENSION]
        index = object_value_start(source, index, EXTENSION)
        index = object_value_start(source, index, "versions")
        container = extension["versions"]
        if version in container:
            index = object_value_start(source, index, version)
            index = object_value_start(source, index, "models")
            container = container[version]["models"]
        else:
            encoded = f'{encode(version)}: ' + encode({"models": [model]}, indent=2)
    _, end = json.JSONDecoder().raw_decode(source, index)
    # Insert bytes only. Even existing extension numbers retain their original precision.
    before = source[:end - 1].rstrip(" \r\n\t")
    insert = ("," if container else "") + "\n" + encoded
    return (before + insert + source[len(before):]).encode("utf-8")


def apply_evidence(args, scratch, raw_base, parent, model, binding):
    canaries = scratch / "canaries"
    canaries.mkdir()
    for source in (args.base / "canaries").glob("*.json"):
        require(source.is_file() and not source.is_symlink(), f"invalid signed-parent canary input: {source}")
        shutil.copyfile(source, canaries / source.name)
    canary = canaries / f"{CANARY_ID}.json"
    data = args.canary_set.read_bytes()
    require(args.canary_set.name == canary.name, "the new canary filename must match its set ID")
    if canary.exists():
        require(canary.read_bytes() == data, "supplied canary differs from the copy in the parent cache")
    else:
        canary.write_bytes(data)
    require(read_json(canary)["set_id"] == CANARY_ID, "canary set ID differs from the DeepSeek model surface")
    evidence_path = scratch / "calibration-report.json"
    evidence_path.write_bytes(args.canary_report.read_bytes())
    evidence = read_json(evidence_path)
    require(evidence["model_id"] == MODEL_ID and evidence["artifact"] == ARTIFACT
            and evidence["engine"] == ENGINE and evidence["canary_set_sha256"] == sha256(canary)
            and evidence["runtime_config"]["ctx_size"] == binding["served_context"]
            and evidence["runtime_config"].get("execution_mode") is None,
            "Core canary evidence must match the new artifact, canary bytes, and exact served context")
    draft, calibrated = scratch / "draft.json", scratch / "calibrated.json"
    version = args.min_app_version
    draft.write_bytes(append_model(raw_base, parent, model, version))
    report = mayhem_json(args.mayhem, "catalog", "apply-canary-reports", "--catalog-path", draft,
                         "--canaries-dir", canaries, "--report", evidence_path, "--output", calibrated)
    require(report["applied_count"] == 1, "Core must apply exactly one DeepSeek calibration report")
    released = read_json(calibrated)[EXTENSION]["versions"][version]["models"][-1]
    require(released["canary"]["fingerprints"].get(ARTIFACT) == evidence["catalog_fingerprint"]
            and hex_digest(evidence["catalog_fingerprint"])
            and released["canary"]["token_prefixes"].get(ARTIFACT),
            "Core did not apply the DeepSeek token fingerprint and prefixes")
    for section, fields in EVIDENCE_FIELDS.items():
        for field in fields:
            if field in released[section]:
                model[section][field] = released[section][field]
    require(released == model, "Core calibration changed fields outside model evidence")
    return append_model(raw_base, parent, model, version)


def prepare(args, scratch):
    price = None if args.stage_only else original_prices(args)
    pinned_file(MANIFEST_PATH, MANIFEST_SHA256)
    pinned_file(args.runtime_recipe, RECIPE_SHA256)
    manifest, recipe = read_json(MANIFEST_PATH), read_json(args.runtime_recipe)
    binding = verified_binding(args, recipe, manifest)
    raw_base, parent, models = verified_parent(args, scratch)
    sidecars, rows, inputs = sidecar_metadata(args, manifest, recipe)
    mirror = check_mirror(args.mirror_inventory, rows) if args.mirror_inventory else None
    snapshot = snapshot_metadata(args, manifest)
    require(all(artifact["artifact_root"] != snapshot["artifact_root"] for model in models
                for artifact in model["artifacts"].values()), "snapshot root already belongs to a parent model")
    upstream = hf_source(manifest["repo"], manifest["canonical_hf_revision"])
    if args.stage_only:
        if args.mirror_plan:
            upload = args.artifact_base.resolve() / "huggingface" / args.mirror_plan.replace("/", "_") / "main"
            require(not args.output.resolve().is_relative_to(upload.resolve()),
                    "stage report must be written outside the verified upload directory")
            check_staged_upload(upload, inputs, rows)
        return (encode({"mode": "stage-only", "model_id": MODEL_ID, "artifact": ARTIFACT,
                        "base_hash": args.base_hash, "upstream_source": upstream, **snapshot,
                        "snapshot_bytes": manifest["total_bytes"], "files": rows, "sidecars": sidecars,
                        "openai_compatible": binding, "mirror": mirror,
                        "target_repo": args.mirror_plan}, indent=2) + "\n").encode("utf-8")
    for sidecar in sidecars.values():
        sidecar["source"] = mirror
    artifact = {"engine": ENGINE, "source": mirror, "upstream_source": upstream,
                "path": MANIFEST_PATH.name, **snapshot, "source_sha256": MANIFEST_SHA256,
                "weights_bytes": manifest["total_bytes"], "min_compute_cap": "12.0", "download_check": True,
                "openai_compatible": binding, "sidecars": sidecars}
    model = model_row(args, binding, artifact, price)
    if args.final:
        return apply_evidence(args, scratch, raw_base, parent, model, binding)
    return append_model(raw_base, parent, model)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--stage-only", action="store_true", help="emit verified local artifact metadata")
    mode.add_argument("--calibration-draft", action="store_true", help="emit an unsigned catalog for Core calibration")
    mode.add_argument("--final", action="store_true", help="emit a version-gated unsigned catalog with approved evidence")
    parser.add_argument("--mayhem", default="mayhem", help="local Core CLI with the DeepSeek runtime schema")
    parser.add_argument("--base", required=True, type=Path, help="released cache with models.json, its signature and canaries/")
    parser.add_argument("--base-hash", required=True, help="independently verified released catalog BLAKE3 hash")
    parser.add_argument("--snapshot-dir", required=True, type=Path, help="clean directory of the pinned GGUFs")
    mirror = parser.add_mutually_exclusive_group()
    mirror.add_argument("--mirror-inventory", type=Path, help="retained HF immutable-revision API JSON with blobs=true")
    mirror.add_argument("--mirror-plan", metavar="REPO", help="stage-only check of an existing TracNetwork upload directory")
    parser.add_argument("--artifact-base", type=Path, help="Core artifact base for --mirror-plan")
    parser.add_argument("--runtime-recipe", type=Path, default=RECIPE_PATH, help="exact recipe committed by the runtime binding")
    parser.add_argument("--runtime-binding", type=Path, help="exact bootstrap binding with measured peaks for --final")
    parser.add_argument("--server-library", required=True, type=Path, help="pinned patched libllama-server-impl.so")
    parser.add_argument("--inference-library", required=True, type=Path, help="pinned inference library with iterative DeepSeek pre-tokenization")
    parser.add_argument("--server-license", type=Path, default=DRAFT / SERVER_LICENSE,
                        help="pinned MIT notice for the patched llama.cpp library")
    parser.add_argument("--license", required=True, type=Path, help="MIT LICENSE from the pinned DeepSeek creator revision")
    parser.add_argument("--license-sha256", required=True, help="independently verified SHA-256 of that creator LICENSE")
    parser.add_argument("--model-surface", type=Path, help="reviewed capability and endpoint contract JSON")
    parser.add_argument("--default-output-tokens", type=int, help="approved default completion limit")
    parser.add_argument("--price-ref", type=Path, help="original au_usd price reference without a rate_map")
    parser.add_argument("--rate-map", type=Path, help="original input, cached-input and output rate-map JSON array")
    parser.add_argument("--approval", type=Path, help="retained commercial approval JSON for the exact price schedule")
    parser.add_argument("--approval-sha256", help="approval SHA-256 confirmed independently of the input file")
    parser.add_argument("--min-app-version", help="first stable Core version supporting the exact DeepSeek runtime")
    parser.add_argument("--min-ram-gib", type=int, help="measured host RAM floor in GiB")
    parser.add_argument("--min-vram-gib", type=int, help="measured GPU VRAM floor in GiB")
    parser.add_argument("--canary-set", type=Path, help=f"{CANARY_ID}.json used for the retained Core calibration")
    parser.add_argument("--canary-report", type=Path, help="retained Core canary report for the exact model and runtime")
    parser.add_argument("--output", required=True, type=Path, help="new local output path")
    args = parser.parse_args()
    if not hex_digest(args.base_hash):
        parser.error("--base-hash must be a lowercase 32-byte hex digest")
    if bool(args.artifact_base) != bool(args.mirror_plan) or (args.mirror_plan and (
            not args.stage_only or not re.fullmatch(r"TracNetwork/[a-zA-Z0-9._-]+", args.mirror_plan))):
        parser.error("--mirror-plan requires --stage-only, a TracNetwork repo, and --artifact-base")
    catalog_inputs = (args.model_surface, args.default_output_tokens, args.price_ref, args.rate_map)
    final_inputs = (args.approval, args.approval_sha256, args.min_app_version, args.min_ram_gib,
                    args.min_vram_gib, args.canary_set, args.canary_report)
    if args.stage_only and any(value is not None for value in (*catalog_inputs, *final_inputs)):
        parser.error("pricing, model surface and qualification inputs belong to catalog modes")
    if not args.stage_only and not (all(catalog_inputs) and args.mirror_inventory):
        parser.error("catalog assembly requires --mirror-inventory, --model-surface, --default-output-tokens, --price-ref and --rate-map")
    if not args.final and any(value is not None for value in final_inputs):
        parser.error("commercial approval and final qualification inputs require --final")
    if args.final:
        if not (all(final_inputs) and args.runtime_binding and hex_digest(args.approval_sha256)
                and args.min_ram_gib > 0 and args.min_vram_gib > 0):
            parser.error("--final requires approval and its digest, measured binding and floors, Core version, and canary evidence")
        version = re.fullmatch(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)", args.min_app_version)
        if not version or tuple(map(int, version[0].split("."))) < FIRST_DEEPSEEK_VERSION:
            parser.error("--min-app-version must be a stable Core version at least " + ".".join(map(str, FIRST_DEEPSEEK_VERSION)))
    if args.output.exists() or args.output.is_symlink() or args.output.resolve().is_relative_to(args.snapshot_dir.resolve()):
        parser.error("--output must be a new path outside the verified snapshot directory")
    try:
        with tempfile.TemporaryDirectory(prefix="mayhem-deepseek-catalog-") as temp_dir:
            result = prepare(args, Path(temp_dir))
        # A concurrent output wins without exposing a partial document.
        with tempfile.NamedTemporaryFile(dir=args.output.parent) as staged:
            staged.write(result)
            staged.flush()
            os.link(staged.name, args.output)
    except (AttributeError, IndexError, KeyError, OSError, TypeError, ValueError) as error:
        parser.exit(1, f"DeepSeek catalog: {error}\n")


if __name__ == "__main__":
    main()
