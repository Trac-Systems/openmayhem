#!/usr/bin/env python3
"""Use the shared native DeepSeek assembler with the 1214 pins."""
import runpy
from pathlib import Path

shared = Path(__file__).resolve().parents[1] / "deepseek-v4.1-flash-1017-iq2-xxs" / "prepare-catalog.py"
profile = runpy.run_path(str(shared), init_globals={"CHECKPOINT": "1214"})
if __name__ == "__main__":
    profile["main"]()
else:
    globals().update({k: v for k, v in profile.items() if not k.startswith("__")})
