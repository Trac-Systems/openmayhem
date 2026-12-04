"""Measure one or two independently filled contexts against the private local vLLM engine."""

import argparse
import concurrent.futures
import hashlib
import json
import re
import secrets
import threading
import time
from pathlib import Path
from urllib.request import build_opener, ProxyHandler, HTTPRedirectHandler, Request


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *_):
        return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model", required=True)
    parser.add_argument("--port", required=True, type=int)
    parser.add_argument("--slots", choices=(1, 2), required=True, type=int)
    parser.add_argument("--context", type=int, default=262144)
    parser.add_argument("--inactivity-timeout", type=int, default=1800)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    if (
        not 1024 <= args.context <= 262144
        or not 1 <= args.port <= 65535
        or args.inactivity_timeout <= 0
    ):
        parser.error("context or port outside test range")
    base = f"http://127.0.0.1:{args.port}"
    output_budget = 128
    target = args.context - output_budget - 8
    client = build_opener(ProxyHandler({}), NoRedirect())

    def request(path, body=None, timeout=None):
        encoded = None if body is None else json.dumps(body).encode()
        return client.open(
            Request(base + path, encoded, {"Content-Type": "application/json"}),
            timeout=timeout or args.inactivity_timeout,
        )

    def form(slot, marks, words):
        word = (" apple", " river")[slot]
        half = words // 2
        content = (
            f"START key {marks[0]}."
            + word * half
            + f"\nMIDDLE key {marks[1]}."
            + word * (words - half)
            + f"\nEND key {marks[2]}. Return the START, MIDDLE and END keys in order, then explain briefly what they identify."
        )
        return {
            "model": args.model,
            "messages": [{"role": "user", "content": content}],
            "chat_template_kwargs": {"reasoning_effort": "off"},
        }

    def prepare(slot):
        marks = [secrets.token_hex(4) for _ in range(3)]
        words = target
        for _ in range(5):
            body = form(slot, marks, words)
            with request("/tokenize", body) as response:
                info = json.load(response)
            count = info["count"]
            if info["max_model_len"] != 262144 or count != len(info["tokens"]):
                raise ValueError(
                    "native tokenizer returned a different limit or inconsistent count"
                )
            if target - 3 <= count <= target:
                return body, count, marks
            words = max(1, round(words * target / count))
        raise ValueError("could not construct exact near-limit prompt")

    ready = threading.Barrier(args.slots)

    def generate(case):
        body, count, marks = case
        ready.wait(timeout=10)
        start = time.monotonic()
        first = last = None
        usage, answer, done, finish = {}, "", False, None
        with request(
            "/v1/chat/completions",
            {
                **body,
                "stream": True,
                "stream_options": {"include_usage": True},
                "temperature": 0.0,
                "max_tokens": output_budget,
            },
        ) as response:
            for line in response:
                if not line.startswith(b"data:"):
                    continue
                payload = line[5:].strip()
                if payload == b"[DONE]":
                    done = True
                    break
                event = json.loads(payload)
                if event.get("error"):
                    raise ValueError("engine returned an SSE error")
                usage = event.get("usage") or usage
                for choice in event.get("choices", []):
                    delta = choice.get("delta", {}).get("content") or ""
                    finish = choice.get("finish_reason") or finish
                    if delta:
                        now = time.monotonic()
                        first = first or now
                        last = now
                        answer += delta
        locations = [answer.lower().find(mark) for mark in marks]
        decoded = usage.get("completion_tokens", 0)
        return {
            "request_sha256": hashlib.sha256(
                json.dumps(body, sort_keys=True).encode()
            ).hexdigest(),
            "native_prompt_tokens": count,
            "usage": usage,
            "finish_reason": finish,
            "stream_done": done,
            "three_ordered_keys": min(locations) >= 0
            and locations == sorted(locations),
            "ttft_seconds": (first - start if first else None),
            "client_decode_tps": (
                (decoded - 1) / (last - first)
                if decoded > 1 and last and first and last > first
                else None
            ),
            "duration_seconds": time.monotonic() - start,
        }

    def os_memory():
        info = Path("/proc/meminfo").read_text()
        return int(re.search(r"^MemAvailable:\s+(\d+)", info, re.M)[1]) * 1024

    def swap_out():
        info = Path("/proc/vmstat").read_text()
        return int(re.search(r"^pswpout\s+(\d+)", info, re.M)[1])

    with args.output.open("x") as report:
        evidence = {
            "schema": 1,
            "model": args.model,
            "slots": args.slots,
            "context": args.context,
            "pass": False,
        }
        try:
            cases = [prepare(i) for i in range(args.slots)]
            total = (
                int(
                    re.search(
                        r"^MemTotal:\s+(\d+)", Path("/proc/meminfo").read_text(), re.M
                    )[1]
                )
                * 1024
            )
            reserve = max(4 * 1024**3, total * 15 // 100)
            peak, low, swap = 0, os_memory(), swap_out()
            with concurrent.futures.ThreadPoolExecutor(args.slots) as pool:
                tasks = [pool.submit(generate, case) for case in cases]
                while any(not task.done() for task in tasks):
                    with request("/metrics", timeout=8) as response:
                        metrics = response.read(8 * 1024 * 1024).decode()
                    running = re.findall(
                        r"^vllm:num_requests_running(?:\{[^\n]*?\})?\s+(\d+(?:\.\d+)?)\s*$",
                        metrics,
                        re.M,
                    )
                    if not running:
                        raise ValueError("scheduler metric missing")
                    peak = max(peak, sum(float(v) for v in running))
                    low = min(low, os_memory())
                    time.sleep(0.5)
            results = [task.result() for task in tasks]
            evidence.update(
                results=results,
                peak_concurrent=peak,
                minimum_available_bytes=low,
                swap_out_pages=swap_out() - swap,
                required_available_bytes=reserve,
            )
            evidence["pass"] = (
                peak >= args.slots
                and low >= reserve
                and evidence["swap_out_pages"] == 0
                and all(
                    r["stream_done"]
                    and r["three_ordered_keys"]
                    and r["usage"].get("prompt_tokens") == r["native_prompt_tokens"]
                    and r["usage"].get("completion_tokens", 0) > 0
                    for r in results
                )
            )
        finally:
            json.dump(evidence, report, indent=2)
            report.write("\n")
    return 0 if evidence["pass"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
