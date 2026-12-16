# Configuration notes

## Accounts are the isolation boundary

Each `accounts` key identifies one billable subscription. Give separate keys to
Anthropic Claude Code, Codex, and Claude Code routed through Z.AI even when the
same worker launcher manages all three. State, burn-rate samples, reset
generations, policy, and fleet actuation remain within that key.

## Utilization policy

An account must set exactly one of:

- `target_utilization`: fraction intended to be consumed when a window resets;
- `reserve_fraction`: fraction intentionally retained at reset.

Window entries inherit the account target and strategy. An entry can replace the
target, replace it with a reserve, select a strategy, or set `enabled: false`.
Unknown/unlisted provider windows inherit account policy so a newly introduced
limit is conservative by default. An override can require `minimum_duration_minutes`
when a provider uses the same window ID for different lengths. If the reported
duration is shorter or missing, the window inherits account policy.

`linear_to_reset` computes:

```text
observed per-worker burn = change in used_fraction / hours / previous workers
required account burn    = (target - used_fraction) / hours until reset
raw workers              = ceil(required account burn / per-worker burn)
```

The controller will not calculate that rate across a reset boundary, from an
interval shorter than `minimum_sample_seconds`, from a negative delta, or from a
zero-worker sample. The most restrictive active window wins. Fleet bounds and
per-cycle step limits are applied last.

When a fresh, below-target account has no prior sample and zero current workers,
`bootstrap_workers` starts a bounded probe. This avoids a zero-worker deadlock
without inventing a burn rate.

Provider percentages may be quantized. A zero delta causes a hold, not a scale
up, because the governor cannot prove that capacity is free.

A window can set `final_target.within_seconds` and `final_target.target_utilization`
to raise its target before reset. With `final_target.catch_up: true`, linear
pacing aims for the ordinary target by the start of that final period. With a
fresh sample and no usable burn history, the controller requests the window's
worker cap while below the ordinary target. At the final period it requests that
cap until reaching the final target. Set `final_target.finish_before_seconds`
to pace toward an earlier deadline when burn can be measured. During the final
period the requested rate increases from the calculated pace toward twice that
pace as the deadline approaches. The controller requests the cap when burn is
unknown or the deadline has arrived and usage remains below target.

Other enabled windows, demand, host admission and fleet step limits still
constrain actuation. The decision journal reports demand and step limits in
`catch_up_limits`. A configured finish deadline takes precedence over banked
credit worker floors. Credit redemption remains manual.

## Sources

### `anthropic_oauth`

Reads the same credential shape as Claude Code and polls the Anthropic OAuth
usage endpoint (`usage_url`, defaulting to `https://api.anthropic.com/api/oauth/usage`).
It refreshes tokens within five minutes of expiry and atomically updates the
credential file while preserving unknown JSON fields. No token is persisted in
governor state.

**This endpoint's shape and availability are controlled by Anthropic, not by
this project, and may change without notice.** It is not documented as a
stable public API; it is the same internal usage surface Claude Code itself
polls. `subgov` only claims to normalize the response shapes it has observed
(legacy named windows and the generic `limits[]` array -- see
[provider surfaces](../research/provider-surfaces.md)), and both `usage_url`
and `token_url` are configurable so a deployment can point at a changed or
mirrored endpoint without a code change.

A parse failure, an HTTP error, or an unexpected response shape from this
source fails that account's cycle before any fleet decision is made --
`source::collect` returns an error, `run_cycle` (`src/main.rs`) catches it,
counts it, and moves on to the next account. The account is never actuated,
scaled, or assumed-healthy on a failed poll, and other accounts in the same
process are unaffected. See the README's
[safety boundaries](../../README.md#safety-boundaries).

### `codex_app_server`

Starts `codex app-server --listen stdio://`, completes initialization, calls
`account/rateLimits/read`, and exits the child. Every entry in
`rateLimitsByLimitId` is retained. Window ids are `<limit_id>.primary` and
`<limit_id>.secondary`; the older `rateLimits` field is a fallback only.

The same read also captures `rateLimitResetCredits.availableCount` and any
optional detail rows. The count, not the row count, is authoritative. The
governor does not call the reset-consumption method; redemption remains in an
interactive, human-controlled Codex surface.

## Banked-reset policy

`banked_resets.enabled` activates pacing whenever a source reports a positive
credit balance. It does not itself authorize redemption. For weekly windows:

```text
natural pace floor = minimum_pace_multiplier * target / window duration
credit need_i = max(target - used, 0) + i * target  # credits sorted by expiry
deadline pace_i = need_i / (hours_to_expiry_i - safety)
required burn = max(natural pace floor, each known deadline pace_i)
slack_i = hours_to_expiry_i - safety - need_i / measured aggregate burn
```

The default multiplier is `2.0`. When a banked reset exists, the effective
weekly target is at least `redeem_at_utilization` (default `1.0`), even if the
ordinary policy preserves a reserve. This makes the next credit ready for a
human to redeem.
Shorter windows continue to constrain the final worker target.

Detailed credit rows may be absent. In that case the governor still enforces
the natural pace floor from the authoritative balance, but cannot calculate a
credit-specific deadline. `deadline_safety_seconds` (default six hours)
advances each known deadline to leave operational margin.

Deadline slack uses aggregate account burn measured across a baseline of at
least 24 hours and multiple quantized samples. The samples are accumulated
across `resets_at` generations, so an out-of-cycle reset re-bases need and
slack on the next poll. A two-sample delta is never used for this estimate.
Governed-worker burn is estimated only after removing exogenous account use
from interactive/operator sessions. When the split cannot be identified from
the observed worker history, the controller reports the split and maximum
feasible pace as unknown, sets `feasible: false`, and does not infer a
per-worker rate from the aggregate number.

The decision publishes `aggregate_burn_per_hour`,
`governed_worker_burn_per_hour`, `exogenous_burn_per_hour`,
`required_burn_per_hour`, `max_feasible_burn_per_hour`, and `feasible`.
Per-credit `slack_hours` is reported with its current severity. A newly crossed
48-hour threshold emits a `banked_reset_advisory` JSONL event at `warn`; below
12 hours it emits `page`, and negative slack emits `infeasible`, including the
required and maximum feasible rates when known. The event is de-duplicated at
each severity and re-armed after recovery or a `resets_at` generation change.

Banked-reset worker targets are capped by `eligible_backlog_capacity` from a
normalized quota snapshot. If no backlog capacity is available, the current
worker count is the cap, so quota headroom alone cannot scale up the fleet.

Set `banked_resets.full_speed: true` together with `enabled: true` to use
the entire verified `eligible_backlog_capacity`, capped by `max_workers`,
while a weekly window and a positive credit balance are available. This
opt-in defaults to `false`. It targets productive admitted work without
waiting for burn-rate learning or an identifiable worker/exogenous split;
the decision reason is `full_speed_banked_reset_work`. Unknown burn and
feasibility diagnostics remain unknown (`feasible: false`). Missing demand
holds the current target with `full_speed_banked_reset_capacity_unknown`;
zero demand drains toward the fleet minimum. Normal scale-up and scale-down
steps still apply, so a shrinking demand target may take several cycles to
drain. Measured shorter-window pacing, shorter-window ceilings, and windows
awaiting a refreshed reset constrain the target before full-speed work can
resume. Shorter windows still learning a burn rate do not block full-speed.
Stale snapshots and the manual redemption latch remain binding. With zero or
missing credits, disabled
banked resets, or no weekly window, ordinary policy continues to apply.

At the threshold, the controller sets
`manual_redemption_recommended: true`, reports the reason
`weekly_window_awaiting_manual_redemption`, and drains toward `min_workers`.
An operator then verifies the account and redeems manually. There is no
`auto_redeem` option, redemption CLI, or reset-consumption call in the
governor. See [ADR-0001](../adr/0001-human-controlled-reset-redemption.md).

The advice is gated on whether the freed quota can actually be used
(`freed_quota_usable` in the decision). A redeemed generation has an observed
consumer only while eligible backlog work exists, or while the measured
exogenous (interactive) burn is positive. Unknown evidence cannot prove the
freed quota unusable, so only a known-empty backlog with no measured
interactive burn gates the advice off: the exhausted window still drains
toward `min_workers` (reason `weekly_window_awaiting_usable_freed_quota`),
but the credit stays banked instead of being recommended for a redemption
nothing can spend. The gate re-evaluates every cycle, so demand arriving in
the same exhausted generation re-arms the advice through the ordinary
generation latch. Sources that never report `eligible_backlog_capacity` keep
the ungated behavior. The same gate applies to any provider whose normalized
snapshot carries reset credits, including a collector reporting banked
resets for a model-scoped window (such as Anthropic's Fable-scoped weekly
cap): quota scoped to a model the governed pool does not run simply never
acquires eligible demand from this fleet, and the gate keeps the advice off
unless measured interactive use can consume it.

### `normalized_http`

Reads the normalized JSON contract directly from an HTTP endpoint. This is
appropriate for a loopback or otherwise access-controlled site-local collector.
Provider credentials remain outside the governor. There is no header, token,
or credential field in this source's configuration at all, by design -- see
[secure HTTP deployment for the Z.AI collector](zai-collector-http-deployment.md)
for how to secure the endpoint itself instead.

### `normalized_file` and `command`

These consume the normalized JSON contract in the README. They are the escape
hatch for provider changes and site-specific collectors. Command stdout is
reserved for the JSON object; diagnostics belong on stderr.

## Fleet integration

The observer measures current workers. Supported types are `static`, `file`,
`command`, and `needle_status`. A command prints either a decimal integer or
`{"current_workers": N}`. `needle_status` counts fresh heartbeat files for one
NEEDLE adapter on the local host:

```yaml
observer:
  type: needle_status
  agent: claude-print
  heartbeat_dir: ~/.needle/state/heartbeats # optional; this is the default
  stale_after_seconds: 60                   # optional; this is the default
```

The observer matches NEEDLE's `{agent}-{worker_id}.json` heartbeat files and
ignores entries older than `stale_after_seconds`. A missing heartbeat directory
means zero workers; malformed matching heartbeats fail the observation so an
invalid count cannot drive scaling.

For a multi-host account, each entry under `fleet.hosts` can set
`max_scale_up_per_cycle` and/or `max_scale_down_per_cycle` to override the
account's corresponding fleet limit for that host. The fields are independent:
an omitted host value inherits the account value, and zero prevents movement in
that direction on that host.

```yaml
fleet:
  max_workers: 12
  max_scale_up_per_cycle: 2
  max_scale_down_per_cycle: 3
  hosts:
    fast-host:
      max_scale_up_per_cycle: 4
      observer: { type: static, workers: 0 }
    cautious-host:
      max_scale_down_per_cycle: 1
      observer: { type: static, workers: 0 }
```

The actuator accepts `none`, `target_file`, `command`, and `needle_run`. Target
files are atomic handoffs to an external reconciler. Command argv is executed
directly, with every `{desired_workers}` occurrence replaced. Shell expansion,
pipes, and redirection do not occur.

`needle_run` takes a repository path and adapter, for example:

```yaml
actuator:
  type: needle_run
  repo: /home/coding/project
  adapter: claude-print
```

It counts tmux sessions matching NEEDLE's `needle-<adapter>-*` naming pattern,
launches the difference with `needle run -w <repo> -a <adapter>`, and scales
down through `needle stop --identifier <full-session-name>`. Scale-down skips
attached sessions and fails without stopping workers if there are too few
detached matches. Use a dedicated adapter for each independently governed pool;
the repo selects the launch workspace, while the adapter's session namespace
defines the pool.

Run `subgov --config governor.yaml doctor` to check each configured NEEDLE
adapter before enabling actuation. The check runs `needle test-agent` without
starting workers, and `needle_run` repeats the bounded readiness check before
it inspects sessions or changes the worker count. A missing adapter, failed
CLI probe, or timeout fails the doctor check and blocks actuation.

Start with `none` or `--observe-only`. Confirm two or more same-generation
samples and decision output before granting process-management authority.

A cross-host observer or actuator reached over SSH (`argv: [ssh, <host>,
...]`) uses this same `command` primitive with no special transport --
see [the SSH remote-command policy](ssh-remote-command-policy.md) for the
injection-safety boundary that shifts once SSH re-parses the remote
command through the remote shell.
