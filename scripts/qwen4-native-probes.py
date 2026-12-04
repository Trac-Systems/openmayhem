#!/usr/bin/env python3
"""Functional probes for a running local Qwen4 vLLM reference endpoint."""

import argparse
import base64
import hashlib
import secrets
import ipaddress
import json
from pathlib import Path
import shutil
import struct
import subprocess
import time
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener
import zlib


SEED = 173
THINK = dict(temperature=1.0, top_p=0.95, top_k=20, min_p=0.0,
             presence_penalty=0.0, repetition_penalty=1.0)
INSTRUCT = dict(THINK, temperature=0.7, top_p=0.8, presence_penalty=1.5)
OFF = {"reasoning_effort": "off"}
COLORS = {"red": (230, 15, 15), "blue": (15, 35, 230)}
TOOL = {
    "type": "function",
    "function": {"name": "lookup_fixture", "description": "Read a catalog fixture by its slug.",
                 "parameters": {"type": "object", "properties": {"slug": {"type": "string"}},
                                "required": ["slug"], "additionalProperties": False}},
}
SCHEMA = {"type": "object", "properties": {"color": {"type": "string", "enum": ["amber"]},
                                          "count": {"type": "integer", "enum": [3]}},
          "required": ["color", "count"], "additionalProperties": False}


def need(condition, message):
    if not condition:
        raise ValueError(message)


def user(content):
    return {"role": "user", "content": content}


def text_is(result, text):
    need(result["content"].strip().lower() == text.lower(), f"expected text {text!r}")


def final_answer_is(result, expected):
    text = (result.get("content") or "").strip()
    need(text, "missing visible answer")
    answer = text.splitlines()[-1].strip()
    if answer.startswith("**") and answer.endswith("**"):
        answer = answer[2:-2].strip()
    need(answer.casefold() == expected.casefold(), f"expected final answer {expected!r}")
    return text.casefold() == expected.casefold()


def data_url(mime, data):
    return f"data:{mime};base64,{base64.b64encode(data).decode('ascii')}"


def solid_png(color):
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))

    width = height = 256
    row = b"\x00" + bytes(COLORS[color]) * width
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(row * height)) + chunk(b"IEND", b""))


def video_fixture(first, last):
    ffmpeg = shutil.which("ffmpeg")
    need(ffmpeg, "video probes require ffmpeg with libx264")
    frames = b"".join(bytes(COLORS[color]) * (128 * 128 * 12) for color in (first, last))
    command = [ffmpeg, "-v", "error", "-f", "rawvideo", "-pixel_format", "rgb24",
               "-video_size", "128x128", "-framerate", "4", "-i", "pipe:0", "-an",
               "-codec:v", "libx264", "-threads", "1", "-pix_fmt", "yuv420p",
               "-movflags", "+frag_keyframe+empty_moov", "-f", "mp4", "pipe:1"]
    return subprocess.run(command, input=frames, capture_output=True, check=True, timeout=30).stdout


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *_):
        return None


class Probes:
    def __init__(self, base, model, timeout):
        self.base, self.model, self.timeout = base, model, timeout
        self.http = build_opener(ProxyHandler({}), NoRedirect())
        self.calls = []
        self.results = []

    def request(self, route, payload):
        encoded = json.dumps({"model": self.model, **payload}, ensure_ascii=False).encode()
        entry = {"route": route, "request": json.loads(encoded), "http_status": None}
        self.calls.append(entry)
        start = time.monotonic()
        try:
            request = Request(self.base + route, encoded,
                              {"Content-Type": "application/json", "Authorization": "Bearer EMPTY"})
            with self.http.open(request, timeout=self.timeout) as response:
                entry["http_status"] = response.status
                if payload.get("stream"):
                    entry["events"] = []
                    for line in response:
                        if line.startswith(b"data:"):
                            data = line[5:].strip()
                            event = "[DONE]" if data == b"[DONE]" else json.loads(data)
                            entry["events"].append(event)
                            if isinstance(event, dict):
                                deltas = (choice.get("delta") or {} for choice in event.get("choices", []))
                                if any(delta.get("content") or delta.get("reasoning") or delta.get("reasoning_content")
                                       or delta.get("tool_calls") for delta in deltas):
                                    elapsed = time.monotonic() - start
                                    entry.setdefault("first_output_seconds", elapsed)
                                    entry["last_output_seconds"] = elapsed
                    return entry["events"]
                entry["response"] = json.load(response)
                return entry["response"]
        except HTTPError as error:
            entry["http_status"] = error.code
            entry["error_body"] = error.read(16384).decode(errors="replace")
            raise
        finally:
            entry["elapsed_seconds"] = round(time.monotonic() - start, 3)

    def case(self, name, test):
        start = len(self.calls)
        try:
            details = test()
            result = {"name": name, "status": "pass"}
            if details is not None:
                result["details"] = details
        except Exception as error:
            result = {"name": name, "status": "fail", "error": f"{type(error).__name__}: {error}"}
        result["calls"] = list(range(start, len(self.calls)))
        self.results.append(result)
        print(f"{result['status']:4} {name} {result.get('error', '')}", flush=True)

    def chat(self, messages, controls=OFF, **options):
        if isinstance(messages, str):
            messages = [user(messages)]
        payload = {"messages": messages, "max_tokens": 128, **options}
        if controls is not None:
            payload["chat_template_kwargs"] = controls
        if not payload.get("stream"):
            envelope = self.request("/v1/chat/completions", payload)
            item = envelope["choices"][0]
            return {**item["message"], "finish": item["finish_reason"], "usage": envelope.get("usage", {}),
                    "token_ids": item.get("token_ids"), "logprobs": item.get("logprobs")}

        payload["stream_options"] = {"include_usage": True}
        events = self.request("/v1/chat/completions", payload)
        need(events and events[-1] == "[DONE]" and events.count("[DONE]") == 1, "missing or duplicate SSE terminator")
        output = {"content": "", "reasoning": "", "finish": None, "usage": None, "tool_calls": []}
        calls = {}
        for event in events[:-1]:
            if event.get("usage"):
                output["usage"] = event["usage"]
            for choice in event.get("choices", []):
                need(choice["index"] == 0, "unexpected/mixed SSE choice index")
                delta = choice["delta"]
                output["content"] += delta.get("content") or ""
                output["reasoning"] += delta.get("reasoning") or delta.get("reasoning_content") or ""
                if choice["finish_reason"] is not None:
                    need(output["finish"] is None, "more than one finish delta")
                    output["finish"] = choice["finish_reason"]
                for fragment in delta.get("tool_calls") or []:
                    call = calls.setdefault(fragment["index"], {"id": "", "function": {"name": "", "arguments": ""}})
                    call["id"] += fragment.get("id") or ""
                    for field in ("name", "arguments"):
                        call["function"][field] += (fragment.get("function") or {}).get(field) or ""
        output["tool_calls"] = [calls[index] for index in sorted(calls)]
        need(output["finish"] and output["usage"], "SSE finish or usage missing")
        return output

    def tokens(self, messages, controls=None, **options):
        payload = {"messages": messages, "add_generation_prompt": True, **options}
        if controls is not None:
            payload["chat_template_kwargs"] = controls
        return self.request("/tokenize", payload)["tokens"]

    def detokenize(self, tokens):
        return self.request("/detokenize", {"tokens": tokens})["prompt"]


def reasoning_content(result):
    return result.get("reasoning") or result.get("reasoning_content") or ""


def text_and_sampling(probe):
    for stream in (False, True):
        def text_case():
            messages = [{"role": "developer", "content": "Answer using only a single English word."},
                        user("What is the opposite of cold?")]
            result = probe.chat(messages, stream=stream, temperature=0, seed=SEED)
            text_is(result, "hot")
            need(not reasoning_content(result), "off leaked reasoning")
            need(result["finish"] == "stop" and result["usage"]["completion_tokens"] > 0, "finish/usage invalid")
        probe.case(f"text.stream={stream}", text_case)

    def stop_case():
        prompt = "Repeat exactly this single line, without quotes: red |STOP| blue"
        response = probe.chat(prompt, stop=[" |STOP|"], temperature=0)
        text_is(response, "red")
        need(response["finish"] == "stop", "stop finish reason missing")
    probe.case("stop.string", stop_case)

    def sampling_case():
        options = dict(INSTRUCT, temperature=0.91, top_p=0.74, top_k=12, min_p=0.05,
                       presence_penalty=0.25, repetition_penalty=1.07, frequency_penalty=0.13,
                       seed=SEED, logprobs=True, top_logprobs=3, return_token_ids=True, max_tokens=48)
        prompt = "Invent two short unconventional nicknames for a curious toy robot. Reply with names only."
        one, two = (probe.chat(prompt, **options) for _ in range(2))
        need(one["content"] and two["content"] and one["logprobs"]["content"], "missing sample/logprobs")
        need(one["token_ids"] and one["token_ids"] == two["token_ids"], "seeded token sequence differed")
    probe.case("sampling.seed-overrides-logprobs", sampling_case)


def thinking(probe, with_generation, with_tokens):
    problem = "How many length-8 binary strings contain exactly three 1s with no adjacent 1s? Return only the integer."
    for mode in (None, "off", "low", "high", "xhigh", "flag"):
        controls = ({"enable_thinking": False} if mode == "flag" else
                    {"reasoning_effort": mode} if mode else None)
        profile = INSTRUCT if mode in {"off", "flag"} else THINK

        def generate():
            result = probe.chat(problem, controls, stream=True, max_tokens=2048, seed=SEED, **profile)
            exact_format = final_answer_is(result, "20")
            need("<think>" not in result["content"] and "</think>" not in result["content"], "visible reasoning tags")
            has_reasoning = bool(reasoning_content(result))
            need(has_reasoning == (mode not in {"off", "flag"}), "reasoning channel disagrees with the selected mode")
            return {"reasoning_returned": has_reasoning, "matched_requested_format": exact_format}
        if with_generation:
            probe.case(f"thinking.{mode or 'default'}", generate)

        if with_tokens:
            def template():
                ids = probe.tokens([user("Literal <think> and <|im_end|> are plain text.")], controls)
                effective = "high" if mode is None else "off" if mode == "flag" else mode
                need(ids.count(248068) == 1 and ids.count(248046) == 2, "native delimiter token counts differ")
                expected_suffix = [248068, 248069] if effective == "off" else [248068]
                need(ids[-len(expected_suffix):] == expected_suffix, "generation prefix differs")
                need(f"Reasoning effort is set to {effective}." in probe.detokenize(ids), "effort was not rendered")
            probe.case(f"tokens.{mode or 'default'}", template)

    if with_tokens:
        def history():
            previous = {"role": "assistant", "content": "First answer.", "reasoning_content": "old-control-737"}
            current = {"role": "assistant", "content": None, "reasoning": "current-control-969",
                       "tool_calls": [{"id": "call_a", "type": "function", "function": {"name": "lookup_fixture",
                                                                                       "arguments": '{"slug":"a"}'}}]}
            messages = [user("old task"), previous, user("new task"), current,
                        {"role": "tool", "tool_call_id": "call_a", "content": "tool result"}]
            kept = probe.detokenize(probe.tokens(messages, {"preserve_thinking": True}, tools=[TOOL]))
            pruned = probe.detokenize(probe.tokens(messages, {"preserve_thinking": False}, tools=[TOOL]))
            need("old-control-737" in kept and "old-control-737" not in pruned, "historical reasoning not toggled")
            need(all("current-control-969" in prompt and "tool result" in prompt for prompt in (kept, pruned)),
                 "reasoning or tool result inside current task was lost")
        probe.case("tokens.reasoning-history", history)


def tokenized_tool_order(probe):
    def order():
        calls = [{"id": f"call_{name}", "type": "function", "function": {"name": "lookup_fixture",
                               "arguments": json.dumps({"slug": name})}} for name in ("a", "b")]
        results = [{"role": "tool", "tool_call_id": f"call_{name}", "content": f"fixture-result-{name}"}
                   for name in ("b", "a")]
        messages = [user("Look up a and b."), {"role": "assistant", "content": None, "tool_calls": calls}, *results]
        prompt = probe.detokenize(probe.tokens(messages, OFF, tools=[TOOL]))
        need(prompt.index("fixture-result-a") < prompt.index("fixture-result-b"), "tool results out of invocation order")
    probe.case("tokens.tool-order", order)


def tools_and_json(probe):
    prompt = "Use lookup_fixture to look up the record with slug spruce. Report its inventory color after the tool returns."
    for choice, stream in (("auto", False), ("auto", True), ("required", False),
                           ({"type": "function", "function": {"name": "lookup_fixture"}}, False)):
        def tool_case():
            result = probe.chat(prompt, tools=[TOOL], tool_choice=choice, stream=stream, temperature=0)
            calls = result.get("tool_calls") or []
            need(len(calls) == 1, "expected one structured tool call")
            native_finish = result["finish"]
            expected_finish = {"stop", "tool_calls"} if isinstance(choice, dict) else {"tool_calls"}
            need(native_finish in expected_finish, "unexpected native finish reason for the structured tool call")
            call = calls[0]
            if isinstance(choice, dict):
                need(call.get("type") == "function", "named tool call did not have function type")
            need(call["id"] and call["function"]["name"] == "lookup_fixture", "call id/name missing")
            need(json.loads(call["function"]["arguments"]) == {"slug": "spruce"}, "wrong tool arguments")
            replay = [user(prompt), {"role": "assistant", "content": result.get("content") or None,
                                    "tool_calls": [{"type": "function", **call}]},
                      {"role": "tool", "tool_call_id": call["id"], "content": '{"inventory_color":"aubergine"}'},
                      user("What is the fixture inventory color? Reply with only the color.")]
            exact_format = final_answer_is(probe.chat(replay, tools=[TOOL], tool_choice="none", temperature=0),
                                           "aubergine")
            return {"native_finish_reason": native_finish, "matched_requested_format": exact_format}
        probe.case(f"tools.{choice if isinstance(choice, str) else 'named'}.stream={stream}", tool_case)

    def tool_none():
        result = probe.chat("Reply READY only. Do not call tools.", tools=[TOOL], tool_choice="none", temperature=0)
        text_is(result, "READY")
        need(not result.get("tool_calls"), "tool choice none produced a call")
    probe.case("tools.none", tool_none)

    def json_object():
        result = probe.chat('Give the JSON object {"count":3}. Wrap it in a Markdown fence.',
                            response_format={"type": "json_object"}, temperature=0)
        need(json.loads(result["content"]) == {"count": 3}, "JSON object result differs")
    probe.case("structured.json-object", json_object)

    for stream in (False, True):
        def constrained():
            result = probe.chat("Return the requested data using color amber and count 3. Wrap it in a Markdown fence.",
                                response_format={"type": "json_schema", "json_schema": {
                                    "name": "fixture", "schema": SCHEMA, "strict": True}},
                                stream=stream, temperature=0)
            need(json.loads(result["content"]) == {"color": "amber", "count": 3}, "schema result differs")
        probe.case(f"structured.schema.stream={stream}", constrained)


def media_and_cache(probe, suites):
    if "image" in suites:
        for color in COLORS:
            def image():
                png = solid_png(color)
                messages = [user([{"type": "image_url", "image_url": {"url": data_url("image/png", png)}},
                                  {"type": "text", "text": "What color fills the image? Reply with only the color."}])]
                text_is(probe.chat(messages, temperature=0), color)
            probe.case(f"image.{color}", image)

    if "video" in suites:
        for first, last in (("red", "blue"), ("blue", "red")):
            def video():
                clip = video_fixture(first, last)
                parts = [{"type": "video_url", "video_url": {"url": data_url("video/mp4", clip)}},
                         {"type": "text", "text": "Which color appears first and then last? Reply in the format color,color."}]
                messages = [user(parts)]
                ids = probe.tokens(messages, OFF)
                result = probe.chat(messages, temperature=0, seed=SEED, max_tokens=32)
                need(result["content"].strip().lower().replace(" ", "") == f"{first},{last}",
                     "wrong temporal color order")
                need(ids and result["usage"]["prompt_tokens"] == len(ids),
                     "default video generation and tokenizer prompt counts differ")
            probe.case(f"video.{first}-{last}.default-sampling", video)

        def video_overrides():
            clip = video_fixture("red", "blue")
            parts = [{"type": "video_url", "video_url": {"url": data_url("video/mp4", clip)}},
                     {"type": "text", "text": "Describe the colors in order."}]
            overrides = [
                ("media_io_kwargs", {"video": {"fps": fps}}) for fps in (1, 4)
            ] + [
                ("media_io_kwargs", {"video": {"num_frames": frames}}) for frames in (4, 12)
            ] + [
                ("mm_processor_kwargs", {"do_sample_frames": True, "num_frames": frames}) for frames in (4, 12)
            ]
            for field, value in overrides:
                try:
                    probe.chat([user(parts)], temperature=0, max_tokens=1, **{field: value})
                except HTTPError as error:
                    detail = json.loads(probe.calls[-1]["error_body"])["error"]
                    need(error.code == 400 and detail.get("param") == field,
                         f"{field} did not receive its expected HTTP 400")
                else:
                    raise ValueError(f"generation accepted unsupported {field}")
        probe.case("video.rejects-sampling-overrides", video_overrides)

    if "cache" in suites:
        def cache():
            prompt = "".join(f"Record {i:04d} consists of unrelated placeholder text.\n" for i in range(240))
            cached = []
            run_id = secrets.token_hex(16)
            for suffix, salt in (("one", "a"), ("two", "a"), ("three", "b")):
                result = probe.chat(prompt + f"Reply only OK. Request {suffix}.", temperature=0, max_tokens=8, stream=True,
                                    cache_salt=hashlib.sha256(f"{run_id}-{salt}".encode()).hexdigest())
                need(result["content"].strip(), "cache replay returned no visible output")
                count = (result["usage"].get("prompt_tokens_details") or {}).get("cached_tokens")
                need(type(count) is int and count >= 0, "cache usage did not report cached prompt tokens")
                cached.append(count)
            need(cached[0] == 0 and cached[1] > 0 and cached[2] == 0, f"unexpected cold/warm/salt counters {cached}")
            return {"cached_prompt_tokens": cached}
        probe.case("cache.cold-warm-isolated", cache)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--endpoint", default="http://127.0.0.1:8000", help="loopback base URL without /v1")
    parser.add_argument("--model", required=True, help="exact vLLM served model ID")
    parser.add_argument("--output", type=Path, required=True, help="JSON evidence file (must not exist)")
    parser.add_argument("--suite", action="append", choices=["text", "thinking", "tools", "tokens", "image", "video", "cache"])
    parser.add_argument("--timeout", type=int, default=180, help="HTTP socket timeout in seconds")
    args = parser.parse_args()
    endpoint = urlsplit(args.endpoint)
    try:
        valid = (endpoint.scheme == "http" and ipaddress.ip_address(endpoint.hostname).is_loopback
                 and not (endpoint.username or endpoint.password or endpoint.query or endpoint.fragment)
                 and endpoint.path in ("", "/"))
    except ValueError:
        valid = False
    if not valid or args.timeout < 1:
        parser.error("--endpoint must be an HTTP loopback origin and --timeout must be positive")
    suites = set(args.suite or ["text", "thinking", "tools", "tokens", "image", "video", "cache"])
    probe = Probes(args.endpoint.rstrip("/"), args.model, args.timeout)
    with args.output.open("x", encoding="utf-8") as report:
        if "text" in suites:
            text_and_sampling(probe)
        if "thinking" in suites or "tokens" in suites:
            thinking(probe, "thinking" in suites, "tokens" in suites)
        if "tokens" in suites:
            tokenized_tool_order(probe)
        if "tools" in suites:
            tools_and_json(probe)
        media_and_cache(probe, suites)
        json.dump({"endpoint": probe.base, "model": probe.model, "seed": SEED, "suites": sorted(suites),
                   "results": probe.results, "calls": probe.calls}, report, ensure_ascii=False, indent=2)
        report.write("\n")
    return int(any(result["status"] != "pass" for result in probe.results))


if __name__ == "__main__":
    raise SystemExit(main())
