# Native Qwen4 35B-A3B Uncensored on GB10

The model ID is `rororova/Qwen4-35B-A3B-Uncensored`. The `q8all` artifact binds the
[Qwen4 conversion](https://huggingface.co/rororova/DGX-Spark-Qwen4-35B-A3B-Uncensored-Fast-HighQuality/tree/01f405c375201c94986ce801789b2324d460a3cb)
to a specific Infernix binary, snapshot manifest and launch recipe. Both the
weight volume and the n-gram volume are required. The model and engine carry
Apache 2.0 licenses. The distribution's packaging scripts carry the MIT license.
See the notices in `runtime/` and the model snapshot.

## Runtime and request handling

Core launches the verified Infernix executable on Linux ARM64. The pinned
container supplies CUDA and FFmpeg libraries. Its default server never starts.
Infernix formats the messages, tools and media for both tokenization and
generation. The local adapter passes the same normalized request to both paths,
including the assistant's tool calls and the corresponding tool results.
The public thinking level `off` maps to `enable_thinking=false` with the effort omitted. The server rejects the template spelling `off` and the template rejects the server spelling `none`.
The managed engine uses `--reproducible` so cache reuse and concurrent requests preserve the signed reference output.

Each session has a 262,144-token input and output budget. The recipe reserves
the entire context per slot in the INT8 KV pool. A provider may advertise fewer
sessions than the runtime can hold. The signed execution profile determines
which input modalities can run concurrently. A two-slot profile requires
simultaneous full-context runs, zero swap-out during the runs and matching
isolated, repeated and overlapping output fingerprints.

## Build the engine for review

Use a clean checkout of [Infernix](https://github.com/eugene-kamenev/Infernix-dgx-spark-gb10/tree/9891ac7ecd30036d21deca74bb98f2d304a616be)
at the revision in the recipe. Set `DRAFT` to this directory's absolute path.
Run these commands from the engine checkout on a GB10 host.

```sh
set -eu
test "$(git rev-parse HEAD)" = 9891ac7ecd30036d21deca74bb98f2d304a616be
git apply --unidiff-zero "$DRAFT/runtime/engine.patch"
sha256sum -c "$DRAFT/runtime/engine-sources.sha256"
docker build -t mayhem-infernix-build "$DRAFT/runtime"
docker run --rm --network none --user "$(id -u):$(id -g)" -e HOME=/tmp \
  -v "$PWD:/src" -w /src mayhem-infernix-build sh -ec '
  cmake -B build-native -G Ninja -DCMAKE_BUILD_TYPE=Release -DCMAKE_CUDA_ARCHITECTURES=121a
  ninja -C build-native -j 8 infernix-serve
  cmake -B build-native -DBUILD_TESTING=ON
  ninja -C build-native -j 8 infernix_tool_call_parser_test infernix_http_stream_refusals_test \
    infernix_qwen3_5_frontend_test infernix_qwen3_5_reasoning_loop_test infernix_openai_schema_test'
docker run --rm --network none --gpus=device=0 --user "$(id -u):$(id -g)" \
  -v "$PWD:/src" -w /src mayhem-infernix-build \
  ctest --test-dir build-native -R '^infernix_(tool_call_parser|http_stream_refusals|qwen3_5_frontend|qwen3_5_reasoning_loop|openai_schema)_test$' \
        --no-tests=error --output-on-failure --timeout 120
```

The engine applies DRY to the last 64 tokens (multiplier 0.8, base 1.75,
allowed length 3). The content guard checks every 256 content tokens. It
recognizes exact periods through 256 characters across a 2,048-character
tail, or a run of 256 identical bytes. It skips tool arguments and constrained
output. Its private finish reason `content_repetition` becomes a terminal
model error in Core. A partial response must never execute a tool or cause
an automatic buyer retry. The reasoning guard keeps its own limits.

OpenMayhem's changes in `runtime/engine.patch` add the local tokenization and
runtime identity interfaces and tests. The signed recipe pins the actual shipping
binary by size and SHA-256. A different build must be reviewed and qualified
before publication.

When the vision encoder allocates a separate workspace on an integrated GPU,
it uses the same estimate of reclaimable file cache as the engine's memory
planner. It preserves 24 GiB of shared memory and limits that workspace to
1 GiB. If the memory query fails, admission refuses the media request.

## Catalog assembly

Run `prepare-catalog.py --help` for the required inputs. Use the same signed
parent and snapshot for mirror planning, calibration and assembly. Verify the
immutable mirror inventory before calibration. The bootstrap binding records
the proposed runtime settings. Replace its provisional memory fields with the
measured values before assembling the final document. The calibration report
supplies the canary fingerprints. Supply the actual concurrency evidence via
`--execution-proof` when qualifying two sessions. The assembler compares the
published extension against the parent after removing the new entries.
