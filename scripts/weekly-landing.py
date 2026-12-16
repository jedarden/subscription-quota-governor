#!/usr/bin/env python3
"""Summarize fresh governor decisions for one weekly reset generation."""

import argparse
from datetime import datetime, timedelta, timezone
import json
import subprocess


def utc(value):
    timestamp = datetime.fromisoformat(value)
    if timestamp.tzinfo is None:
        raise ValueError("timestamp requires a UTC offset")
    return timestamp.astimezone(timezone.utc)


def journal_time(value):
    return value.strftime("%Y-%m-%d %H:%M:%S UTC")


def landing(reset, samples, first_post_reset, finish_before_seconds):
    if not samples:
        return {"verdict": "no_samples"}

    samples.sort(key=lambda sample: sample["observed_at"])
    last = samples[-1]
    first_99 = next((sample for sample in samples if sample["used_fraction"] >= 0.99), None)
    first_full = next((sample for sample in samples if sample["used_fraction"] >= 1.0), None)
    catch_up = next((sample for sample in samples if sample["reason"] in
                     ("paced_to_finish_deadline", "final_target_catch_up")), None)
    pre_deadline = [sample for sample in samples
                    if sample["seconds_before_reset"] >= finish_before_seconds]
    if first_full and first_full["seconds_before_reset"] > 6 * 3600:
        verdict = "exhausted_early"
    elif first_full and first_full["seconds_before_reset"] >= finish_before_seconds:
        verdict = "observed_full_by_deadline"
    elif first_full:
        verdict = "first_observed_full_after_deadline"
    elif last["seconds_before_reset"] <= finish_before_seconds:
        verdict = "below_full_after_deadline"
    else:
        verdict = "no_sample_at_or_after_deadline"
    return {
        "verdict": verdict,
        "last_pre_reset": last,
        "last_pre_deadline": pre_deadline[-1] if pre_deadline else None,
        "first_at_least_99_percent": first_99,
        "first_full": first_full,
        "first_catch_up": catch_up,
        "first_post_reset": first_post_reset,
        "first_sample_at": samples[0]["observed_at"],
        "seconds_of_generation_observed": int(
            (reset - utc(samples[0]["observed_at"])).total_seconds()),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("unit")
    parser.add_argument("reset", type=utc, help="ISO 8601 reset timestamp in UTC")
    parser.add_argument("windows", nargs="+")
    parser.add_argument("--finish-before-seconds", type=int, default=3600)
    args = parser.parse_args()
    result = subprocess.run(
        ["journalctl", "--user", "-u", args.unit, "--no-pager", "-o", "cat",
         "--since", journal_time(args.reset - timedelta(days=8)),
         "--until", journal_time(args.reset + timedelta(minutes=20)),
         "--grep", '"event":"decision"'],
        capture_output=True, text=True,
    )
    # journalctl returns 1 with no output when the grep has no matches.
    if result.returncode and (result.returncode != 1 or result.stderr or result.stdout):
        raise SystemExit(result.stderr.strip() or f"journalctl exited {result.returncode}")
    by_window = {window: [] for window in args.windows}
    post_reset = {}
    for line in result.stdout.splitlines():
        event = json.loads(line)
        decision = event["decision"]
        observed_at = utc(decision["observed_at"])
        if decision["stale"]:
            continue
        for window in decision["windows"]:
            window_id = window["id"]
            window_reset = utc(window["resets_at"])
            if window_id not in by_window:
                continue
            if (observed_at >= args.reset
                    and window_reset > args.reset + timedelta(seconds=90)):
                post_reset.setdefault(window_id, {
                    "observed_at": observed_at.isoformat(),
                    "resets_at": window_reset.isoformat(),
                    "used_fraction": window["used_fraction"],
                })
            if (observed_at > window_reset
                    or abs(window_reset - args.reset) > timedelta(seconds=90)):
                continue
            by_window[window_id].append({
                "observed_at": observed_at.isoformat(),
                "seconds_before_reset": int((window_reset - observed_at).total_seconds()),
                "used_fraction": window["used_fraction"],
                "target_utilization": window["target_utilization"],
                "reason": window["reason"],
                "window_desired_workers": window["desired_workers"],
                "desired_workers": decision["desired_workers"],
                "current_workers": decision["current_workers"],
                "observe_only": event["observe_only"],
                "catch_up_limits": decision.get("catch_up_limits"),
            })
    print(json.dumps({
        "event": "weekly_landing",
        "unit": args.unit,
        "reset": args.reset.isoformat(),
        "finish_deadline": (args.reset - timedelta(seconds=args.finish_before_seconds)).isoformat(),
        "windows": {window: landing(args.reset, samples, post_reset.get(window),
                                     args.finish_before_seconds)
                    for window, samples in by_window.items()},
    }))


if __name__ == "__main__":
    main()
