#!/usr/bin/env python3
"""Anthropic configuration wrapper for the shared productive fleet adapter.

The copied Codex module is shared implementation, not a second controller.
This wrapper never reads Codex settings or quota and changes no other prefix.
"""
import argparse
import importlib.util
import json
from pathlib import Path
import sys

from subgov_adapter_common import describe_error


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--settings", required=True)
    parser.add_argument("mode", choices=["demand", "refresh", "observe", "actuate", "install-lane", "remove-lane"])
    parser.add_argument("value", nargs="?")
    args = parser.parse_args()
    settings = json.loads(Path(args.settings).read_text())
    max_workers = settings.get("max_workers")
    if (settings.get("version") != 1 or settings.get("host") != "codinghome"
            or settings.get("agent") != "claude-print"
            or settings.get("prefix") != "sg-claude-anthropic-"
            or type(max_workers) is not int or not 1 <= max_workers <= 6
            or settings.get("lane_label") != "subgov-anthropic-productive"
            or settings.get("adopted_workers")):
        raise ValueError("unexpected Anthropic ownership")
    if not isinstance(settings.get("demand"), dict):
        raise ValueError("missing ready-bead workspace scope")
    spec = importlib.util.spec_from_file_location("productive", Path(__file__).with_name("codex-productive.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    if args.mode == "demand":
        print(json.dumps(module.demand(settings)))
    elif args.mode == "refresh":
        module.refresh(settings)
    elif args.mode == "observe":
        print(json.dumps(module.observe(settings)))
    elif args.mode == "actuate":
        module.actuate(settings, int(args.value))
    else:
        module.install_lane(settings, args.value, remove=args.mode == "remove-lane")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print("Anthropic productive adapter failed: "
              + type(error).__name__ + ": " + describe_error(error), file=sys.stderr)
        sys.exit(1)
