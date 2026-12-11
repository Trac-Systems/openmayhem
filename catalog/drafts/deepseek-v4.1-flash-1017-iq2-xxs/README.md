# DeepSeek V4.1 Flash 1017 native qualification

The selected artifact is ISTA GSQ-RCO IQ2_XXS. The reference host is the Linux x86-64 RTX PRO 6000 Blackwell 96 GB. The owner approved this host for this GGUF on December 11. The intended provider envelope is one session at 262,144 tokens. The model's native context is 1,048,576 tokens. Discovery must distinguish the two.

The seven-file snapshot totals 249,806,466,016 bytes. Its sorted manifest SHA-256 is `1e046e8876f9c9092cbba0eb78093bd7d193c6df4100d67417a19c203f5c97c0`. Shard six is the publisher's shared Engram file with the required split filename. The BF16 vision projector is part of the snapshot. The upstream MIT license must accompany its mirror.

The runtime candidate is the upstream Linux amd64 CUDA container at `ghcr.io/ggml-org/llama.cpp@sha256:a40a63f3714fb74a3a1fc9b95d78bf96560fc7c56e90b7ec2f29f5e358e8bbe3`. Its binary reported build 13151 and commit `f7c9e791e` on the reference host. The private text comparison used build 13146. Canary fingerprints for the release must come from the release runtime.

| Surface | Intended behavior | Evidence required for signing |
| --- | --- | --- |
| Sampling | Temperature 1.0 and top-p 1.0 by default | Capture sampling cases including deterministic replay |
| Reasoning | Thinking toggle, integer effort 1–100, and published aliases low / high / max for 50 / 75 / 100. Default effort 75 when enabled | Compare rendered prompts and exercise settings through the native API and chat tools |
| Text and image input | Consume images in user or tool history through the pinned projector | Contrasting image fixtures, text controls, exact input accounting |
| Chat, structured responses and tools | Preserve tool arguments, IDs, results, histories and the terminal stream event | Verified native conformance matrix including streaming and structured outputs |
| Context and cache | Advertise the actual per-slot limit and retain the prefix across turns | Verify context admission, repeat attribution, GPU and host memory after loading the projector |
| Operator settings | One GPU, one slot, pinned build, verified files and a measured host memory budget | Core must own and identify the runtime; other backends retain their signed profiles |

The draft contract for Chat Completions, Responses, Completions and HF multimodal chat accepts `chat_template_kwargs.reasoning_effort` as a JSON integer from 1 through 100 and `chat_template_kwargs.enable_thinking` as a boolean. The top-level `reasoning_effort` string still accepts `off`, `low`, `high` and `max`. Omitting the controls uses `high` (75). Setting `enable_thinking` to `false` works by itself or alongside `off`. An explicit preset can accompany an integer only when both select the same effort. Contradictory controls return a request error.

Core uses the existing signed speciality levels for provider routing and voucher checks. Integers 1–50 select `low`, 51–75 select `high` and 76–100 select `max`. The normalized request retains the original integer for the provider's chat template.

The private comparison produced 293 seconds cold prefill at 260,834 tokens and a 0.365-second first token on prefix reuse. These are comparison measurements. Release proof requires the signed native binding, independent verifier evidence, price anchors and confirmed paid settlement.

[Creator card and reference encoder](https://huggingface.co/deepseek-ai/DeepSeek-V4.1-Flash-1017/tree/08c8657f02291e11b6f6b63e0e16014f8e748518) · [Quantizer instructions and projector](https://huggingface.co/ISTA-DASLab/DeepSeek-V4.1-Flash-1017-GSQ-RCO-GGUF/tree/65d53bc8be65123e255ff02f3ded958b6dbf54fd)

## Image counting in the runtime candidate

The stock b13151 count endpoint builds placeholder image buffers. The DeepSeek preprocessor needs decoded pixels and returned HTTP 500 for a valid 112 × 112 PNG on RTX. The test stopped before inference. The candidate [one-line server change](count-image-tokens.patch) passes actual image data through the same tokenizer that handles generation. It returns the number of input positions without invoking the language-model decoder. The release must check correct counts and answers for contrasting images and ordinary text, and retain bounded payload and work limits.

The managed runtime also pins the inference library from this same llama.cpp revision. Apply `deepseek-tokenizer.patch` before building the `llama` target. It segments the three expressions used by the checkpoint's `joyai-llm` pre-tokenizer iteratively. The reference corpus produced identical segment boundaries across 19,400 ordinary short inputs. The updated library also processed long inputs across ASCII, punctuation, combining marks, CJK and whitespace. The GPU backends come from the pinned CUDA image.

The reference build uses the pinned upstream source commit above on Ubuntu 24.04 x86-64. Apply the patch with `git apply --check` and `git apply`. Configure a Release shared build with Ninja, GGML_NATIVE=OFF, GGML_BACKEND_DL=ON, GGML_CUDA=OFF, LLAMA_BUILD_TESTS=OFF, LLAMA_BUILD_EXAMPLES=OFF, LLAMA_BUILD_SERVER=ON, LLAMA_BUILD_UI=OFF and LLAMA_USE_PREBUILT_UI=OFF. Build the `llama-server-impl` target. Only `bin/libllama-server-impl.so` enters the catalog as a signed sidecar. The runtime keeps the upstream image's CUDA, tensor, model, projector and common libraries. Before loading weights, use eager symbol resolution against the pinned container and verify the sidecar length, digest and mount. The candidate output measures 5,004,576 bytes with SHA-256 `0c46be987b08e428c81ec1253c4ef573f70e206df2f756bedc1b61f9b9a32a94`.

The corrected runtime passed both color tests. Each image cost 203 input tokens in the runtime's usage report, matching the count before generation. A repeated 2,409-token text prompt reported 2,405 cached tokens. A tool request returned a structured call and the expected arguments. The [runtime probe results](runtime-probe-results.json) retain the observations.

Paid verification must compare the accepted input, cached-input and output rates with the signed receipt and the settled charge. The engine's prefix-cache counter alone cannot prove a discount. The DeepSeek reader counts the prompt on the selected runtime before reserving credit. The provider reports fresh input, reused input, and all sampled output as three separate units. Signed checkpoints preserve the input split across a retry. The final receipt must agree with the completed stream. Live settlement verification is required before opening this market. See [the Core prefix-cache billing description](../../../crates/mayhem-engine/PREFIX_CACHING.md).

## Opening prices

On December 11, 2026 at 03:50 UTC, OpenRouter’s public model list returned the following rates for its standard `deepseek/deepseek-v4.1-flash-1017` entry. The owner selected 30% of each for the opening Tier 1 schedule. The references are a launch snapshot. Subsequent market prices can move under OpenMayhem’s usual pricing rules. [OpenRouter model API](https://openrouter.ai/api/v1/models) · [DeepSeek V4.1 Flash 1017](https://openrouter.ai/deepseek/deepseek-v4.1-flash-1017)

| USD per million tokens | OpenRouter | OpenMayhem Tier 1 |
| --- | ---: | ---: |
| Input | 0.045 | 0.0135 |
| Cached input | 0.0025 | 0.00075 |
| Output | 0.25 | 0.075 |

The [opening rate map](initial-rate-map.json) encodes those three prices in atto-USD per thousand units. The [verified mirror](https://huggingface.co/TracNetwork/mayhem-catalog-DeepSeek-V4.1-Flash-1017-IQ2-XXS/tree/4fb94fe68fe3ceeed31baeccb27e3356ad5fb44b) contains the seven weight/projector files, patched server library, recipe, manifest and both licenses. Core computed snapshot artifact root `f01029870c8e7b0cb92af5921b58da47758915eff89eaca3554e5ccbc35daa0e`.
