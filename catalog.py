#!/usr/bin/env python3
"""Regenerate src/catalog.txt from models.dev's v2 catalog.

Keeps only what axe can act on: OpenAI chat-completions models that support
tools and reasoning with a controllable level (toggle or effort), reduced to
the thinking ladder. Run from the repo root; the output is committed and
embedded in the binary.
"""

import json
import sys
import urllib.request

URL = "https://models.dev/experimental/v2.0/api.json"
LADDER = ["none", "minimal", "low", "medium", "high", "xhigh", "max"]
OUT = "src/catalog.txt"


def shape(reasoning):
    supported = [v for v in (reasoning.get("effort") or []) if v in LADDER]
    toggle = bool(reasoning.get("toggle"))
    if not any(v != "none" for v in supported):
        return None
    mask = 0
    for i, level in enumerate(LADDER):
        if level in supported:
            mask |= 1 << i
    default = None
    d = reasoning.get("default")
    if isinstance(d, dict) and d.get("type") == "effort" and d.get("value") in LADDER:
        default = LADDER.index(d["value"])
    return mask, default, toggle


def main():
    request = urllib.request.Request(URL, headers={"User-Agent": "axe-catalog/1"})
    with urllib.request.urlopen(request, timeout=60) as response:
        catalog = json.load(response)
    headers = []
    models = []
    for provider, entry in catalog.items():
        env = entry.get("env") or []
        hosts = set()
        rows = []
        for model_id, model in (entry.get("models") or {}).items():
            caps = model.get("capabilities") or {}
            reasoning = caps.get("reasoning") or {}
            if not reasoning.get("supported"):
                continue
            if (caps.get("tools") or {}).get("supported") is not True:
                continue
            api = (model.get("api") or {}).get("chat-completions")
            if not isinstance(api, dict):
                continue
            base = api.get("base_url") or ""
            host = base.split("://", 1)[-1].split("/", 1)[0]
            if host:
                hosts.add(host)
            s = shape(reasoning)
            if s is None:
                continue
            mask, default, toggle = s
            rows.append((model_id, mask, default, toggle))
        if not rows:
            continue
        headers.append(
            "\t".join(
                [
                    "p",
                    provider,
                    ",".join(sorted(set(env))),
                    ",".join(sorted(hosts)),
                ]
            )
        )
        for model_id, mask, default, toggle in sorted(rows):
            models.append(
                "\t".join(
                    [
                        "m",
                        provider,
                        model_id,
                        str(mask),
                        "-" if default is None else str(default),
                        "t" if toggle else "0",
                    ]
                )
            )
    text = "\n".join(sorted(headers) + sorted(models)) + "\n"
    with open(OUT, "w") as f:
        f.write(text)
    print(f"{OUT}: {len(headers)} providers, {len(models)} models, {len(text)} bytes")


if __name__ == "__main__":
    sys.exit(main())
