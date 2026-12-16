# Subscription Governor

`subgov` is a provider-neutral quota governor for subscription-backed AI coding
agents. It observes reset windows, learns quota burn per worker, and publishes or
applies a conservative worker target. One process can govern separate
`claude-anthropic`, `codex`, and `claude-zai` accounts without confusing the
protocol used by an agent with the subscription that pays for it.

The initial release includes native quota collectors for:

- Claude Code's Anthropic OAuth usage surface;
- Codex's documented `account/rateLimits/read` app-server method;
- normalized JSON over files, HTTP, or command output for Z.AI and custom
  integrations.

The Codex collector also reports banked rate-limit reset credits through the
supported App Server protocol. An optional policy can increase weekly quota
consumption to a configured minimum pace (2x by default), account for known
credit expiration dates, and tell an operator when manual redemption is due.
The governor never redeems a credit.

## Why account identity is explicit

An agent speaking the Anthropic protocol may actually consume Z.AI Coding Plan
quota. `subgov` therefore keys all policy and state by a configured account name.
Fleet labels and provider protocol names have no effect on quota attribution.

## Install and try it

```console
cargo install --path .
subgov --config examples/claude-code.yaml check
subgov --config examples/codex.yaml snapshot codex
subgov --config examples/all-three.yaml run --once --observe-only
```

The [Linux release guide](docs/notes/releasing.md) documents the pinned build
command, artifact checksums, provenance format, and Forgejo package location.

The [live terminal dashboard](docs/dashboard.md) shows consumption rates,
remaining-quota projections, agent counts and scaling policy across configured
accounts using cached telemetry:

```console
subgov dashboard --configs ~/.config/subgov/claude-anthropic.yaml ~/.config/subgov/codex.yaml ~/.config/subgov/claude-zai-managed.yaml
```

Run in `--observe-only` mode for at least two polling intervals before enabling
actuation. The `linear_to_reset` strategy deliberately holds the current target
until it has two observations in the same reset generation; zero observed delta
is not treated as free capacity. An empty fleet starts at the configurable
`bootstrap_workers` value so the governor can learn an initial burn rate.

## Federation configuration

An optional `federation` block identifies this host and its peers. An omitted
block or an empty `peers` list preserves single-host controller decisions. The
shipped `all-three.yaml` and `claude-code.yaml` examples show the empty list.

```yaml
federation:
  host_id: codinghome
  instance_id_file: /path/to/federation-instance-id
  peers:
    - host_id: gmktec
      argv: [ssh, gmktec, subgov, peer-state, --json]
  peer_stale_after_seconds: 120
  peer_expiry_seconds: 1800
  repo_owners:
    https://git.example.org/team/repo.git: codinghome
```

The instance id file defaults to a sibling of `state_path`. A peer with no
`argv` uses a bounded SSH pull. Set `primary: false` on a secondary host to
derive host-specific worker prefixes. `subgov check` validates the static peer,
prefix and scale-up bounds without contacting a peer; `subgov peers` pulls the
configured peers and reports their current workers, age, staleness and workspace
overlap. A failed pull is reported as stale.

State schema v8 reads older state files. Before its first save over an older
file, it preserves the exact prior bytes as `<state_path>.pre-v8`. To return to
a v7 binary, stop the v8 process, restore that snapshot to `state_path`, then
start v7. The snapshot is created once and retained for later rollback.

## Configurable utilization

Utilization is a fraction from `0.0` to `1.0`. Set either a consumption target or
a reserve; they are equivalent:

```yaml
utilization:
  target_utilization: 0.85 # consume up to 85% by reset
  # reserve_fraction: 0.15 # equivalent; do not set both
  strategy: linear_to_reset
  stale_after_seconds: 900
  stale_behavior: hold
  minimum_sample_seconds: 300
  windows:
    weekly_scoped:
      target_utilization: 0.90
    five_hour:
      reserve_fraction: 0.20
```

A window can also raise its target near the reset, so a reserve kept for interactive
use is spent instead of lost. It never lowers the ordinary target:

```yaml
  windows:
    weekly:
      final_target:
        within_seconds: 172800   # the last 48 hours
        target_utilization: 0.98
```

An override may also set `enabled: false`. Unlisted windows inherit the account
default. Every observed window is evaluated independently and the smallest
worker target wins, so a weekly limit can constrain a five-hour window and vice
versa.

Strategies:

- `linear_to_reset` learns burn per worker and aims to reach the configured
  utilization at reset.
- `ceiling_only` runs at `max_workers` below the target and `min_workers` at or
  above it. It is useful for bursty pools but intentionally aggressive.

Stale data never scales up. `stale_behavior: hold` retains the current worker
count; `min_workers` drains toward the configured minimum. Per-cycle scale-up
and scale-down limits apply to every decision.

## Codex banked resets

Banked-reset pacing is separate from ordinary utilization policy and disabled
by default. Enable detection and pacing with:

```yaml
banked_resets:
  enabled: true
  minimum_pace_multiplier: 2.0
  redeem_at_utilization: 1.0
  deadline_safety_seconds: 21600
```

While credits are available, weekly windows are paced toward at least one full
generation every `window duration / minimum_pace_multiplier`. If detailed
expiration rows are available, the controller raises that pace enough to use
each known credit before its deadline. Shorter quota windows remain hard
constraints and can still hold or drain the fleet.

At `redeem_at_utilization`, the decision emits
`manual_redemption_recommended: true` and drains toward `min_workers`. The
advice is gated on `freed_quota_usable`: with a known-empty eligible backlog
and no measured interactive burn, a redeemed generation would have no
consumer, so the exhausted window drains under
`weekly_window_awaiting_usable_freed_quota` while the credit stays banked
until demand returns. A human must inspect the account and redeem through an
interactive Codex surface. The governor has no reset-consumption command,
configuration, or provider call.

## Quota and fleet adapters

Quota sources normalize to this JSON contract:

```json
{
  "observed_at": "2026-09-12T12:00:00Z",
  "fresh": true,
  "eligible_backlog_capacity": 3,
  "windows": [
    {
      "id": "weekly",
      "used_fraction": 0.42,
      "resets_at": "2026-09-17T00:00:00Z",
      "duration_minutes": 10080,
      "reached": false
    }
  ],
  "reset_credits": {
    "available_count": 2,
    "credits": [
      {
        "id": "example-credit-id",
        "reset_type": "weekly",
        "status": "available",
        "expires_at": "2026-10-04T12:00:00Z"
      }
    ]
  }
}
```

`reset_credits` is optional for generic sources. `available_count` is the
authoritative balance; providers may omit or cap the optional detail list.
`eligible_backlog_capacity` is also optional and gives the number of workers
that current eligible queued work can use. While banked reset credits are
available, this caps the requested fleet size; if absent, the current worker
count is the cap and quota headroom alone does not scale up the fleet.

Use `source.type: command` for another observer; the command must emit exactly
one normalized object on stdout. Commands are argument arrays and never passed
through a shell.

Fleet observers can be a static value, a file containing an integer, a command
printing an integer (or `{"current_workers": N}`), or `needle_status` counting
fresh heartbeats for a configured NEEDLE adapter. Actuators can write an atomic
target file or execute an argv array containing
`{desired_workers}`. A `none` actuator makes observe-only deployment the safe
default.

See [architecture decisions](docs/adr/README.md),
[configuration notes](docs/notes/configuration.md),
[controller ownership preflight](docs/notes/runbooks/controller-ownership.md),
[configuration compatibility policy](docs/notes/compatibility.md),
[dependency pinning and audit policy](docs/notes/dependency-policy.md),
[state backup and removal](docs/notes/state-backup-and-removal.md),
[secure HTTP deployment for the Z.AI collector](docs/notes/zai-collector-http-deployment.md),
[operator runbooks](docs/notes/runbooks/README.md),
[SSH remote-command policy](docs/notes/ssh-remote-command-policy.md),
the [implementation plan](docs/plan/plan.md), the [changelog](CHANGELOG.md), a
[hardened systemd service example](deploy/systemd/), and the ready-to-edit
[Claude Code](examples/claude-code.yaml), [Codex](examples/codex.yaml), and
[Claude-on-Z.AI](examples/claude-zai.yaml) examples.

## Safety boundaries

- Only one process may own a state file; an advisory lock rejects a second.
- State and target files are replaced atomically.
- OAuth tokens are read from Claude Code's credential file and are never sent
  to logs, stdout, command arguments, or state. A refresh updates the credential
  file atomically with mode `0600`.
- Codex authentication remains inside the installed `codex` process.
- Reset-credit redemption is always a human action. The governor only observes
  the balance, adjusts worker pacing, and emits a recommendation.
- Z.AI authentication remains inside a site-local collector; `subgov` reads
  only the normalized, non-secret quota projection.
- Source or account failures are isolated; a failed account is not actuated.

## License

MIT

Z.ai accounts can explicitly opt in to a bounded completed-request throughput
search with `utilization.zai_saturation: {}`. See the
[policy and telemetry contract](docs/zai-saturation.md) and the
[observe-only example](examples/zai-saturation.yaml). Defaults for existing
accounts are unchanged; production enablement requires separate validation.
