# DeepSeek V4.1 Flash 1214

Core 0.2.320 adds the exact native model ID `deepseek-ai/DeepSeek-V4.1-Flash-1214`.
Keep the prior 1017 catalog entry intact. Its weights, projector, runtime recipe
and calibration evidence cannot be substituted for 1214.

The [reference implementation](https://huggingface.co/deepseek-ai/DeepSeek-V4.1-Flash-1214/tree/1589ebaad349c28fa53ee02584ff0b48c1728522)
defines the template, reasoning effort and sampling defaults. The selected
[AtomicChat snapshot](https://huggingface.co/AtomicChat/DeepSeek-V4.1-Flash-1214-GSQ-RCO-GGUF/tree/253fc5128d161f8824a2f3a52f7335dfdf71685f)
contains seven IQ2_XXS GGUF parts with IQ4_NL Engram and a BF16 projector.
The flat snapshot totals 249,963,750,848 bytes. The mirror also includes the
manifest, recipe, two pinned llama.cpp libraries and both licenses.

| Surface | Required behavior for qualification |
| --- | --- |
| Context | Advertise 262,144 tokens shared by input and output in one session. Preserve the 1,048,576 native limit separately. |
| Sampling | Temperature and top-p default to 1.0. Exercise deterministic canaries. |
| Reasoning | Support thinking off and integer effort 1–100. Low, high and max mean 50, 75 and 100. Default enabled effort is 75. |
| Tools | Verify tool arguments, IDs, multiple calls, tool results and streaming termination using the 1214 template. |
| Media | Verify text, images, vision on tool results and validated video input. |
| Billing | Separate fresh prompt, prefix hit and generated model tokens in signed receipts. Check cancellation, completion and recovery. |

The initial rate map sets $0.024 per million fresh input tokens, $0.0018 per
million cached input tokens and $0.030 per million output tokens. Rates are
denominated in atomic USD per 1,000 tokens in the draft.

Run `prepare-catalog.py --help` for assembly options. This invokes the shared
assembler with 1214 pins. Use the signed parent and a clean, verified snapshot.
Only append to the versioned extension after the full Core qualification, measured
memory evidence, mirror verification and price approval pass. Never publish the
bootstrap binding as a qualified entry.
