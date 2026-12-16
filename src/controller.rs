use crate::config::{AccountConfig, BackpressureConfig, StaleBehavior, Strategy};
use crate::model::{same_reset_generation, QuotaSnapshot, QuotaWindow};
use crate::state::{
    AccountState, AggregateBurnSample, BackpressureMode, BackpressureState, WindowSample,
};
use anyhow::{bail, Result};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct Decision {
    pub account: String,
    pub observed_at: DateTime<Utc>,
    pub current_workers: u32,
    pub desired_workers: u32,
    pub stale: bool,
    pub windows: Vec<WindowDecision>,
    /// The window whose raw desired count won the §9.6 multi-window
    /// arbitration (the minimum across `windows`), before banked-reset
    /// floors and step limits are applied. `None` for a stale decision,
    /// which observes no windows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding_window: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub banked_resets: Option<BankedResetDecision>,
    /// Present only when utilization.backpressure is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backpressure: Option<BackpressureDecision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saturation: Option<crate::saturation::SaturationDecision>,
    /// Plan §23.4: fresh same-adapter workers the governor does not own (the
    /// roster floor). Zero, and omitted from events, for an unscoped account.
    #[serde(skip_serializing_if = "is_zero")]
    pub unowned_workers: u32,
    /// Plan §23.4: the pool-wide target the elastic `desired_workers` was
    /// derived from. Present only when `unowned_workers` is non-zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_total: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catch_up_limits: Option<CatchUpLimits>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CatchUpLimits {
    pub fleet_max_workers: u32,
    pub requested_workers: u32,
    pub at_fleet_ceiling: bool,
    pub eligible_backlog_capacity: Option<u32>,
    pub demand_limited: bool,
    pub scale_up_step_limited: bool,
    pub scale_down_step_limited: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct BackpressureDecision {
    pub state: BackpressureMode,
    pub fraction: Option<f64>,
    /// Whether the cap lowered the quota controller's desired worker count.
    pub brake_changed: bool,
    /// True when signal loss timed out an active phase during this cycle.
    pub released_on_signal_loss: bool,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl Decision {
    /// Re-expresses a decision made over the whole pool (owned plus unowned
    /// workers) in terms of the elastic tier the governor actually controls
    /// (plan §23.4): `desired_elastic = desired_total - unowned`, floored at
    /// zero. The governor never stops unowned workers to make room, so a
    /// floor at or above target yields zero elastic workers.
    pub fn into_elastic(mut self, unowned: u32) -> Self {
        if unowned == 0 {
            return self;
        }
        self.desired_total = Some(self.desired_workers);
        self.unowned_workers = unowned;
        self.current_workers = self.current_workers.saturating_sub(unowned);
        self.desired_workers = self.desired_workers.saturating_sub(unowned);
        self
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct WindowDecision {
    pub id: String,
    pub used_fraction: f64,
    pub target_utilization: f64,
    pub resets_at: DateTime<Utc>,
    pub desired_workers: u32,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_burn_per_worker_hour: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BankedResetDecision {
    pub available_count: u64,
    pub governing_window: String,
    pub minimum_pace_multiplier: f64,
    pub required_burn_per_hour: f64,
    /// Account-level burn measured over at least 24 hours and multiple
    /// quantized samples. This includes interactive Codex sessions.
    pub aggregate_burn_per_hour: Option<f64>,
    /// Estimated usage attributable to governed workers after the
    /// exogenous account component is removed.
    pub governed_worker_burn_per_hour: Option<f64>,
    pub exogenous_burn_per_hour: Option<f64>,
    /// Highest pace supported by the measured worker rate and worker cap.
    pub max_feasible_burn_per_hour: Option<f64>,
    pub feasible: bool,
    /// Worker ceiling derived from eligible backlog, or the current worker
    /// count when no backlog observation is available.
    pub eligible_backlog_capacity: u32,
    pub desired_workers: u32,
    /// Whether a generation freed by redemption would have an observed
    /// consumer: eligible backlog work for the governed fleet, or measured
    /// interactive burn outside it. Unknown evidence cannot prove the freed
    /// quota unusable, so only a known-empty backlog with no measured
    /// interactive burn gates [`Self::manual_redemption_recommended`] off.
    pub freed_quota_usable: bool,
    /// A human should redeem one credit before resuming this weekly window.
    pub manual_redemption_recommended: bool,
    pub deadline_missed: bool,
    pub reason: String,
    pub known_expirations: Vec<DateTime<Utc>>,
    pub credit_deadlines: Vec<CreditDeadlineAssessment>,
    /// Newly crossed advisory thresholds to publish to the operator.
    pub advisories: Vec<CreditDeadlineAdvisory>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AdvisorySeverity {
    Warn,
    Page,
    Infeasible,
}

impl AdvisorySeverity {
    pub fn rank(self) -> u8 {
        match self {
            Self::Warn => 1,
            Self::Page => 2,
            Self::Infeasible => 3,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct CreditDeadlineAssessment {
    pub credit_id: String,
    pub expires_at: DateTime<Utc>,
    pub need: f64,
    pub required_burn_per_hour: Option<f64>,
    pub slack_hours: Option<f64>,
    pub severity: Option<AdvisorySeverity>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CreditDeadlineAdvisory {
    pub credit_id: String,
    pub expires_at: DateTime<Utc>,
    pub severity: AdvisorySeverity,
    pub slack_hours: f64,
    pub required_burn_per_hour: Option<f64>,
    pub max_feasible_burn_per_hour: Option<f64>,
    pub feasible: bool,
}

/// Plan §23.4: sizes the whole pool (owned plus unowned workers, since both
/// spend the same quota) and returns the result in elastic terms. The fleet
/// range is shifted by `unowned`, so `min_workers`/`max_workers` bound only the
/// elastic tier, and the governor never asks for fewer workers than the floor
/// already provides. With `unowned == 0` this is exactly [`evaluate`].
pub fn evaluate_pool(
    account_name: &str,
    config: &AccountConfig,
    snapshot: &QuotaSnapshot,
    prior: &AccountState,
    owned: u32,
    unowned: u32,
    now: DateTime<Utc>,
) -> Result<Decision> {
    if unowned == 0 {
        return evaluate(account_name, config, snapshot, prior, owned, now);
    }
    let mut pooled = config.clone();
    pooled.fleet.min_workers = pooled.fleet.min_workers.saturating_add(unowned);
    pooled.fleet.max_workers = pooled.fleet.max_workers.saturating_add(unowned);
    evaluate(
        account_name,
        &pooled,
        snapshot,
        prior,
        owned.saturating_add(unowned),
        now,
    )
    .map(|decision| decision.into_elastic(unowned))
}

/// Applies the optional provider-pressure brake after pool evaluation, while
/// the decision is already expressed in elastic (owned-worker) terms.
pub fn apply_backpressure(
    decision: &mut Decision,
    policy: &BackpressureConfig,
    prior: &BackpressureState,
    snapshot: &QuotaSnapshot,
    min_workers: u32,
    now: DateTime<Utc>,
) -> BackpressureState {
    let fraction = snapshot
        .backpressure
        .as_ref()
        .and_then(|sample| sample.upstream_429_fraction);
    let usable_fraction = (!decision.stale).then_some(fraction).flatten();
    let mut state = prior.clone();
    let mut released_on_signal_loss = false;

    if let Some(fraction) = usable_fraction {
        state.last_usable_sample_at = Some(snapshot.observed_at);
        match state.mode {
            BackpressureMode::Normal => {
                if fraction > policy.hold_above {
                    state.mode = BackpressureMode::Hold;
                }
                state.quiet_cycles = 0;
            }
            BackpressureMode::Hold => {
                if fraction > policy.step_down_above {
                    state.mode = BackpressureMode::StepDown;
                    state.quiet_cycles = 0;
                } else if fraction < policy.recover_below {
                    state.quiet_cycles = state.quiet_cycles.saturating_add(1);
                    if state.quiet_cycles >= policy.quiet_cycles {
                        state.mode = BackpressureMode::Normal;
                        state.quiet_cycles = 0;
                    }
                } else {
                    state.quiet_cycles = 0;
                }
            }
            BackpressureMode::StepDown => {
                if fraction < policy.recover_below {
                    state.quiet_cycles = state.quiet_cycles.saturating_add(1);
                    if state.quiet_cycles >= policy.quiet_cycles {
                        state.mode = BackpressureMode::Hold;
                        state.quiet_cycles = 0;
                    }
                } else {
                    state.quiet_cycles = 0;
                }
            }
        }
    } else if state.mode != BackpressureMode::Normal {
        let signal_age_seconds = state
            .last_usable_sample_at
            .map(|last| now.signed_duration_since(last).num_seconds().max(0) as u64);
        if signal_age_seconds.is_none_or(|age| age >= policy.signal_loss_release_seconds) {
            state = BackpressureState::default();
            released_on_signal_loss = true;
        }
    }

    let cap = match state.mode {
        BackpressureMode::Normal => decision.desired_workers,
        BackpressureMode::Hold => decision.current_workers.max(min_workers),
        BackpressureMode::StepDown => decision.current_workers.saturating_sub(1).max(min_workers),
    };
    let before = decision.desired_workers;
    decision.desired_workers = before.min(cap);
    if decision.unowned_workers > 0 {
        decision.desired_total = Some(
            decision
                .desired_workers
                .saturating_add(decision.unowned_workers),
        );
    }
    decision.backpressure = Some(BackpressureDecision {
        state: state.mode,
        fraction,
        brake_changed: decision.desired_workers < before,
        released_on_signal_loss,
    });
    state
}

pub fn evaluate(
    account_name: &str,
    config: &AccountConfig,
    snapshot: &QuotaSnapshot,
    prior: &AccountState,
    current_workers: u32,
    now: DateTime<Utc>,
) -> Result<Decision> {
    let fleet = &config.fleet;
    let age_seconds = now
        .signed_duration_since(snapshot.observed_at)
        .num_seconds()
        .max(0) as u64;
    let stale = !snapshot.fresh || age_seconds > config.utilization.stale_after_seconds;
    if stale {
        let raw = match config.utilization.stale_behavior {
            StaleBehavior::Hold => current_workers,
            StaleBehavior::MinWorkers => fleet.min_workers,
        };
        // §9.1: neither stale behavior may increase workers. apply_step_limits alone is
        // not enough here -- MinWorkers can raise `raw` above `current_workers` when the
        // fleet's configured floor exceeds the observed count, and its own upward step
        // allowance would then climb toward that floor. Capping at current_workers keeps
        // the downward step limit (still applied inside apply_step_limits) while making
        // the "never increase while stale" invariant hold unconditionally.
        return Ok(Decision {
            account: account_name.to_owned(),
            observed_at: snapshot.observed_at,
            current_workers,
            desired_workers: apply_step_limits(raw, current_workers, config).min(current_workers),
            stale: true,
            windows: Vec::new(),
            binding_window: None,
            banked_resets: None,
            backpressure: None,
            saturation: None,
            unowned_workers: 0,
            desired_total: None,
            catch_up_limits: None,
        });
    }

    let banked_available = config.banked_resets.enabled
        && snapshot
            .reset_credits
            .as_ref()
            .is_some_and(|credits| credits.available_count > 0);
    let mut decisions = Vec::new();
    let mut reserve_reached = false;
    let mut has_catch_up = false;
    let mut has_finish_deadline = false;
    for window in &snapshot.windows {
        let Some(policy) = config
            .utilization
            .policy_for(&window.id, window.duration_minutes)
        else {
            continue;
        };
        // A banked-reset generation should be consumed before it is replaced.
        // Raising only weekly windows preserves ordinary policy for shorter
        // provider limits while preventing an account-level 90% target from
        // making a 100%-redemption threshold unreachable.
        let remaining = window.resets_at - now;
        let policy_target = policy.target_at(remaining.num_seconds());
        let catch_up = policy.final_target.as_ref().filter(|end| end.catch_up);
        has_catch_up |= catch_up.is_some();
        has_finish_deadline |= catch_up.is_some_and(|end| end.finish_before_seconds.is_some());
        let reserve_phase =
            catch_up.filter(|end| remaining.num_seconds() > end.within_seconds as i64);
        let final_phase = catch_up.filter(|_| reserve_phase.is_none());
        let finish_buffer = final_phase.and_then(|end| end.finish_before_seconds);
        let catch_up_reason = if reserve_phase.is_some() {
            Some("probe_reserve_pace")
        } else {
            final_phase.map(|_| "final_target_catch_up")
        };
        let target = if banked_available
            && reserve_phase.is_none()
            && is_weekly_window(window.duration_minutes)
        {
            policy_target.max(config.banked_resets.redeem_at_utilization)
        } else {
            policy_target
        };
        reserve_reached |=
            reserve_phase.is_some() && (window.reached || window.used_fraction >= target);
        let mut burn_per_worker = None;
        let (desired, reason) = if window.reached || window.used_fraction >= target {
            (fleet.min_workers, "target_reached")
        } else if window.resets_at <= now {
            (current_workers, "reset_due")
        } else if final_phase.is_some()
            && finish_buffer.is_none_or(|buffer| remaining.num_seconds() <= buffer as i64)
        {
            (fleet.max_workers, "final_target_catch_up")
        } else {
            match policy.strategy {
                Strategy::CeilingOnly => (fleet.max_workers, "below_ceiling"),
                Strategy::LinearToReset => {
                    match prior.windows.get(&window.id).filter(|sample| {
                        same_reset_generation(sample.resets_at, window.resets_at)
                            && (policy.burn_rate_window_seconds.is_some()
                                || snapshot
                                    .observed_at
                                    .signed_duration_since(sample.observed_at)
                                    .num_seconds()
                                    >= config.utilization.minimum_sample_seconds as i64)
                            && window.used_fraction >= sample.used_fraction
                            && sample.workers > 0
                    }) {
                        Some(sample) => {
                            match policy.burn_rate_window_seconds.map_or_else(
                                || {
                                    estimate_burn_per_worker(sample, window, snapshot.observed_at)
                                        .map_or(BurnEstimate::NoObservedBurn, BurnEstimate::Rate)
                                },
                                |seconds| {
                                    estimate_window_burn(
                                        prior.aggregate_burn_history.get(&window.id),
                                        window,
                                        snapshot.observed_at,
                                        current_workers,
                                        seconds,
                                        config.utilization.stale_after_seconds,
                                    )
                                },
                            ) {
                                BurnEstimate::Rate(per_worker) => {
                                    burn_per_worker = Some(per_worker);
                                    let mut pace_time = reserve_phase.map_or(remaining, |end| {
                                        remaining
                                            - chrono::Duration::seconds(end.within_seconds as i64)
                                    });
                                    let mut urgency = 1.0;
                                    let mut reason = "paced_to_reset";
                                    if let (Some(end), Some(buffer)) = (final_phase, finish_buffer)
                                    {
                                        pace_time -= Duration::seconds(buffer as i64);
                                        // Increase the burn request from 1× at the start of
                                        // the final period toward 2× at the finish deadline.
                                        let runway = (end.within_seconds - buffer) as f64;
                                        urgency = 2.0
                                            - pace_time.num_milliseconds() as f64
                                                / (runway * 1000.0);
                                        reason = "paced_to_finish_deadline";
                                    }
                                    let remaining_hours =
                                        pace_time.num_milliseconds() as f64 / 3_600_000.0;
                                    let required_rate =
                                        urgency * (target - window.used_fraction) / remaining_hours;
                                    let workers = workers_for_rate(required_rate, per_worker);
                                    (workers, reason)
                                }
                                _ if let Some(reason) = catch_up_reason => {
                                    (fleet.max_workers, reason)
                                }
                                BurnEstimate::InsufficientHistory => {
                                    (current_workers, "insufficient_burn_history")
                                }
                                BurnEstimate::NoObservedBurn => {
                                    (current_workers, "no_observed_burn")
                                }
                            }
                        }
                        None if let Some(reason) = catch_up_reason => (fleet.max_workers, reason),
                        None if current_workers == 0 => {
                            (fleet.bootstrap_workers, "bootstrap_burn_rate")
                        }
                        None => (current_workers, "learning_burn_rate"),
                    }
                }
            }
        };
        let desired = desired.clamp(fleet.min_workers, fleet.max_workers);
        decisions.push(WindowDecision {
            id: window.id.clone(),
            used_fraction: window.used_fraction,
            target_utilization: target,
            resets_at: window.resets_at,
            desired_workers: desired,
            reason: reason.to_owned(),
            observed_burn_per_worker_hour: burn_per_worker,
        });
    }
    if decisions.is_empty() {
        bail!("account {account_name}: no enabled quota windows were observed");
    }
    // §9.6: "the account result is the minimum of those counts." Ties fall to
    // the first matching window in snapshot order (Iterator::min_by_key's
    // documented tie-break), since the plan does not prescribe one.
    let binding = decisions
        .iter()
        .min_by_key(|decision| decision.desired_workers);
    let ordinary_desired = binding
        .map(|decision| decision.desired_workers)
        .unwrap_or(current_workers);
    let binding_window = binding.map(|decision| decision.id.clone());
    let banked_resets =
        banked_reset_decision(config, snapshot, &decisions, prior, current_workers, now);
    let short_window_reached = decisions.iter().any(|decision| {
        decision.reason == "target_reached"
            && snapshot
                .windows
                .iter()
                .find(|window| window.id == decision.id)
                .is_some_and(|window| !is_weekly_window(window.duration_minutes))
    });
    let raw_desired = match &banked_resets {
        _ if reserve_reached => ordinary_desired,
        Some(plan) if plan.manual_redemption_recommended => plan.desired_workers,
        _ if has_finish_deadline => ordinary_desired,
        Some(plan) if config.banked_resets.full_speed => {
            // A productive-work target replaces burn-rate learning, but a
            // shorter provider window's measured pace, ceiling, or pending
            // refresh still constrains the fleet.
            decisions
                .iter()
                .filter(|decision| {
                    decision.reason == "reset_due"
                        || (matches!(
                            decision.reason.as_str(),
                            "target_reached" | "paced_to_reset"
                        ) && snapshot.windows.iter().any(|window| {
                            window.id == decision.id && !is_weekly_window(window.duration_minutes)
                        }))
                })
                .fold(plan.desired_workers, |desired, guard| {
                    desired.min(guard.desired_workers)
                })
        }
        Some(plan) if !plan.manual_redemption_recommended && !short_window_reached => {
            ordinary_desired.max(plan.desired_workers)
        }
        _ => ordinary_desired,
    };
    // Ready-bead demand bounds every provider/strategy, including ordinary
    // Anthropic pacing. Keep gradual scale-down, but never bootstrap past work.
    let backlog_cap = snapshot.eligible_backlog_capacity.unwrap_or(u32::MAX);
    let demand_bounded = raw_desired.min(backlog_cap);
    let stepped_desired = apply_step_limits(demand_bounded, current_workers, config);
    let desired_workers = banked_resets.as_ref().map_or(stepped_desired, |plan| {
        if config.banked_resets.full_speed {
            // Preserve normal downward steps for existing workers, but a
            // configured minimum cannot start workers beyond known work.
            // Missing capacity resolves to current_workers, so cannot grow.
            stepped_desired.min(current_workers.max(plan.eligible_backlog_capacity))
        } else {
            stepped_desired.min(plan.eligible_backlog_capacity)
        }
    });
    let desired_workers = desired_workers.min(current_workers.max(backlog_cap));
    Ok(Decision {
        account: account_name.to_owned(),
        observed_at: snapshot.observed_at,
        current_workers,
        desired_workers,
        stale: false,
        windows: decisions,
        binding_window,
        banked_resets,
        backpressure: None,
        saturation: None,
        unowned_workers: 0,
        desired_total: None,
        catch_up_limits: has_catch_up.then_some(CatchUpLimits {
            fleet_max_workers: fleet.max_workers,
            requested_workers: raw_desired,
            at_fleet_ceiling: raw_desired == fleet.max_workers,
            eligible_backlog_capacity: snapshot.eligible_backlog_capacity,
            demand_limited: demand_bounded < raw_desired || desired_workers < stepped_desired,
            scale_up_step_limited: stepped_desired < demand_bounded,
            scale_down_step_limited: stepped_desired > demand_bounded,
        }),
    })
}

fn banked_reset_decision(
    config: &AccountConfig,
    snapshot: &QuotaSnapshot,
    decisions: &[WindowDecision],
    prior: &AccountState,
    current_workers: u32,
    now: DateTime<Utc>,
) -> Option<BankedResetDecision> {
    if !config.banked_resets.enabled {
        return None;
    }
    let credits = snapshot.reset_credits.as_ref()?;
    if credits.available_count == 0 {
        return None;
    }
    let window = snapshot
        .windows
        .iter()
        .filter(|window| is_weekly_window(window.duration_minutes))
        .max_by(|left, right| left.used_fraction.total_cmp(&right.used_fraction))?;
    let decision = decisions.iter().find(|decision| decision.id == window.id)?;
    let duration_hours = window.duration_minutes? as f64 / 60.0;
    let target = decision
        .target_utilization
        .max(config.banked_resets.redeem_at_utilization);
    let mut required_burn_per_hour =
        config.banked_resets.minimum_pace_multiplier * target / duration_hours;

    let mut known_credits: Vec<_> = credits
        .credits
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|credit| credit.status == "available")
        .filter_map(|credit| credit.expires_at.map(|expires_at| (expires_at, credit)))
        .collect();
    known_credits.sort_by_key(|(expires_at, credit)| (*expires_at, credit.id.clone()));
    let known_expirations = known_credits
        .iter()
        .map(|(expires_at, _)| *expires_at)
        .collect::<Vec<_>>();
    let safety_hours = config.banked_resets.deadline_safety_seconds as f64 / 3_600.0;
    let burn = estimate_aggregate_burn(
        prior.aggregate_burn_history.get(&window.id),
        window,
        snapshot.observed_at,
        current_workers,
    );
    let eligible_backlog_capacity = snapshot
        .eligible_backlog_capacity
        .unwrap_or(current_workers)
        .min(config.fleet.max_workers);
    let max_feasible_burn_per_hour = burn.as_ref().and_then(|burn| {
        burn.exogenous_burn_per_hour
            .zip(burn.per_worker_burn_per_hour)
            .map(|(exogenous, per_worker)| {
                exogenous + per_worker * f64::from(eligible_backlog_capacity)
            })
    });
    let mut deadline_missed = false;
    let mut credit_deadlines = Vec::with_capacity(known_credits.len());
    let mut advisories = Vec::new();
    for (index, (expiration, credit)) in known_credits.iter().enumerate() {
        let hours_to_expiry =
            expiration.signed_duration_since(now).num_milliseconds() as f64 / 3_600_000.0;
        let available_hours = hours_to_expiry - safety_hours;
        let need = (target - window.used_fraction).max(0.0) + index as f64 * target;
        let deadline_rate = (available_hours > 0.0).then_some(need / available_hours);
        if let Some(rate) = deadline_rate {
            required_burn_per_hour = required_burn_per_hour.max(rate);
        } else if need > 0.0 {
            deadline_missed = true;
        }

        let slack_hours = burn
            .as_ref()
            .filter(|burn| burn.aggregate_burn_per_hour > 0.0)
            .map(|burn| hours_to_expiry - safety_hours - need / burn.aggregate_burn_per_hour);
        let severity = slack_hours.and_then(advisory_severity);
        let rank_before = prior
            .credit_alerts
            .get(&credit.id)
            .filter(|state| same_reset_generation(state.resets_at, window.resets_at))
            .map(|state| state.severity)
            .unwrap_or(0);
        let required = deadline_rate;
        credit_deadlines.push(CreditDeadlineAssessment {
            credit_id: credit.id.clone(),
            expires_at: *expiration,
            need,
            required_burn_per_hour: required,
            slack_hours,
            severity,
        });
        if let (Some(severity), Some(slack_hours)) = (severity, slack_hours) {
            if severity.rank() > rank_before {
                advisories.push(CreditDeadlineAdvisory {
                    credit_id: credit.id.clone(),
                    expires_at: *expiration,
                    severity,
                    slack_hours,
                    required_burn_per_hour: required,
                    max_feasible_burn_per_hour,
                    feasible: required
                        .zip(max_feasible_burn_per_hour)
                        .is_some_and(|(required, maximum)| maximum >= required),
                });
            }
        }
    }

    let feasible =
        max_feasible_burn_per_hour.is_some_and(|maximum| maximum >= required_burn_per_hour);

    let threshold = config.banked_resets.redeem_at_utilization;
    // Once a generation reaches redemption, lower later readings cannot
    // resume worker pacing. The hold ends only when the reset changes.
    let reached_in_this_generation = prior
        .history
        .get(&window.id)
        .filter(|history| same_reset_generation(history.resets_at, window.resets_at))
        .is_some_and(|history| history.max_used_fraction >= threshold);
    let threshold_reached =
        window.reached || window.used_fraction >= threshold || reached_in_this_generation;
    // Gate the redemption advice on the freed quota having a consumer
    // (ADR-0001 keeps redemption a human decision, so the governor must not
    // request one it cannot justify): a known-empty backlog with no measured
    // interactive burn cannot spend a freshly redeemed generation, so the
    // credit stays banked. The gate re-evaluates every cycle, so demand
    // arriving mid-generation re-arms the advice through the same latch.
    let freed_quota_usable = snapshot
        .eligible_backlog_capacity
        .is_none_or(|capacity| capacity > 0)
        || burn
            .as_ref()
            .and_then(|burn| burn.exogenous_burn_per_hour)
            .is_some_and(|rate| rate > 0.0);
    let manual_redemption_recommended = threshold_reached && freed_quota_usable;
    let (desired_workers, reason) = if manual_redemption_recommended {
        (
            config.fleet.min_workers,
            "weekly_window_awaiting_manual_redemption",
        )
    } else if threshold_reached {
        // An exhausted window still drains -- ordinary pacing reaches the
        // same fleet minimum -- but the hold awaits usable demand or the
        // natural reset, not a redemption the freed quota cannot justify.
        (
            config.fleet.min_workers,
            "weekly_window_awaiting_usable_freed_quota",
        )
    } else if config.banked_resets.full_speed {
        if window.resets_at <= now {
            (current_workers, "banked_reset_window_awaiting_refresh")
        } else {
            (
                eligible_backlog_capacity,
                if snapshot.eligible_backlog_capacity.is_some() {
                    "full_speed_banked_reset_work"
                } else {
                    "full_speed_banked_reset_capacity_unknown"
                },
            )
        }
    } else if deadline_missed {
        (
            eligible_backlog_capacity,
            "banked_reset_expiry_deadline_missed",
        )
    } else if let Some(burn) = &burn {
        if let (Some(per_worker), Some(exogenous)) = (
            burn.per_worker_burn_per_hour.filter(|rate| *rate > 0.0),
            burn.exogenous_burn_per_hour,
        ) {
            let worker_rate = (required_burn_per_hour - exogenous).max(0.0);
            let desired = workers_for_rate(worker_rate, per_worker).clamp(
                config.fleet.min_workers.min(eligible_backlog_capacity),
                eligible_backlog_capacity,
            );
            (
                desired,
                if known_expirations.is_empty() {
                    "minimum_banked_reset_pace"
                } else {
                    "banked_reset_expiry_pace"
                },
            )
        } else {
            (current_workers, "learning_banked_reset_worker_split")
        }
    } else if current_workers == 0 {
        (
            config
                .fleet
                .bootstrap_workers
                .min(eligible_backlog_capacity),
            "bootstrap_banked_reset_burn_rate",
        )
    } else {
        (
            current_workers.min(eligible_backlog_capacity),
            "learning_banked_reset_24h_burn_rate",
        )
    };

    Some(BankedResetDecision {
        available_count: credits.available_count,
        governing_window: window.id.clone(),
        minimum_pace_multiplier: config.banked_resets.minimum_pace_multiplier,
        required_burn_per_hour,
        aggregate_burn_per_hour: burn.as_ref().map(|burn| burn.aggregate_burn_per_hour),
        governed_worker_burn_per_hour: burn
            .as_ref()
            .and_then(|burn| burn.governed_worker_burn_per_hour),
        exogenous_burn_per_hour: burn.as_ref().and_then(|burn| burn.exogenous_burn_per_hour),
        max_feasible_burn_per_hour,
        feasible,
        eligible_backlog_capacity,
        desired_workers,
        freed_quota_usable,
        manual_redemption_recommended,
        deadline_missed,
        reason: reason.to_owned(),
        known_expirations,
        credit_deadlines,
        advisories,
    })
}

fn advisory_severity(slack_hours: f64) -> Option<AdvisorySeverity> {
    if slack_hours < 0.0 {
        Some(AdvisorySeverity::Infeasible)
    } else if slack_hours < 12.0 {
        Some(AdvisorySeverity::Page)
    } else if slack_hours < 48.0 {
        Some(AdvisorySeverity::Warn)
    } else {
        None
    }
}

#[cfg(test)]
mod advisory_threshold_tests {
    use super::*;

    #[test]
    fn deadline_advisory_thresholds_are_strict_and_ordered() {
        assert_eq!(
            advisory_severity(-0.001),
            Some(AdvisorySeverity::Infeasible)
        );
        assert_eq!(advisory_severity(0.0), Some(AdvisorySeverity::Page));
        assert_eq!(advisory_severity(11.999), Some(AdvisorySeverity::Page));
        assert_eq!(advisory_severity(12.0), Some(AdvisorySeverity::Warn));
        assert_eq!(advisory_severity(47.999), Some(AdvisorySeverity::Warn));
        assert_eq!(advisory_severity(48.0), None);
    }
}

#[derive(Clone, Copy, Debug)]
struct BurnInterval {
    elapsed_hours: f64,
    burned_fraction: f64,
    governed_workers_x2: u32,
    split_interval: bool,
}

#[derive(Clone, Copy, Debug)]
struct AggregateBurnEstimate {
    aggregate_burn_per_hour: f64,
    exogenous_burn_per_hour: Option<f64>,
    governed_worker_burn_per_hour: Option<f64>,
    per_worker_burn_per_hour: Option<f64>,
}

/// Measure account burn over a 24-hour-or-longer baseline using every
/// quantized observation in the interval. Generation changes contribute the
/// new generation's observed usage, while same-generation decreases are
/// treated as censored/reset data and never as negative burn.
fn estimate_aggregate_burn(
    history: Option<&std::collections::VecDeque<AggregateBurnSample>>,
    current: &QuotaWindow,
    observed_at: DateTime<Utc>,
    governed_workers: u32,
) -> Option<AggregateBurnEstimate> {
    let mut samples = history
        .into_iter()
        .flat_map(|samples| samples.iter().cloned())
        .collect::<Vec<_>>();
    if samples
        .last()
        .is_none_or(|sample| sample.observed_at < observed_at)
    {
        samples.push(AggregateBurnSample {
            observed_at,
            used_fraction: current.used_fraction,
            resets_at: current.resets_at,
            governed_workers,
        });
    }
    samples.sort_by_key(|sample| sample.observed_at);
    samples.dedup_by_key(|sample| sample.observed_at);

    let cutoff = observed_at - Duration::hours(24);
    let first = samples
        .iter()
        .rposition(|sample| sample.observed_at <= cutoff)?;
    let samples = &samples[first..];
    if samples.len() < 3 {
        return None;
    }
    let elapsed_hours = samples
        .last()?
        .observed_at
        .signed_duration_since(samples[0].observed_at)
        .num_milliseconds() as f64
        / 3_600_000.0;
    if elapsed_hours < 24.0 {
        return None;
    }

    let mut intervals = Vec::new();
    for pair in samples.windows(2) {
        let [previous, next] = pair else {
            unreachable!()
        };
        let elapsed = next
            .observed_at
            .signed_duration_since(previous.observed_at)
            .num_milliseconds() as f64
            / 3_600_000.0;
        if elapsed <= 0.0 {
            continue;
        }
        let same_generation = same_reset_generation(previous.resets_at, next.resets_at);
        let burned_fraction = if same_generation {
            (next.used_fraction - previous.used_fraction).max(0.0)
        } else {
            next.used_fraction.max(0.0)
        };
        intervals.push(BurnInterval {
            elapsed_hours: elapsed,
            burned_fraction,
            governed_workers_x2: previous.governed_workers + next.governed_workers,
            split_interval: same_generation,
        });
    }
    let measured = intervals
        .iter()
        .map(|interval| interval.burned_fraction)
        .sum::<f64>();
    if !measured.is_finite() || measured <= 0.0 {
        // A flat quantized series is censored evidence, not proof of a zero
        // burn rate, so callers must keep learning rather than divide by it.
        return None;
    }
    let aggregate = measured / elapsed_hours;
    let exogenous = estimate_exogenous_burn(&intervals, aggregate);
    let governed = exogenous.map(|exogenous| (aggregate - exogenous).max(0.0));
    let worker_hours = intervals
        .iter()
        .map(|interval| interval.elapsed_hours * f64::from(interval.governed_workers_x2) / 2.0)
        .sum::<f64>();
    let per_worker = governed
        .filter(|_| worker_hours > 0.0)
        .map(|governed| governed * elapsed_hours / worker_hours);
    Some(AggregateBurnEstimate {
        aggregate_burn_per_hour: aggregate,
        exogenous_burn_per_hour: exogenous,
        governed_worker_burn_per_hour: governed,
        per_worker_burn_per_hour: per_worker,
    })
}

/// Estimate the exogenous component from zero-worker intervals when they
/// exist. Otherwise use a robust line intercept across worker-count bands.
/// With only one nonzero worker count the split is unidentifiable, so return
/// `None` instead of attributing interactive usage to governed workers.
fn estimate_exogenous_burn(intervals: &[BurnInterval], aggregate: f64) -> Option<f64> {
    let mut bands: std::collections::BTreeMap<u32, (f64, f64)> = std::collections::BTreeMap::new();
    for interval in intervals.iter().filter(|interval| interval.split_interval) {
        let entry = bands.entry(interval.governed_workers_x2).or_default();
        entry.0 += interval.elapsed_hours;
        entry.1 += interval.burned_fraction;
    }
    if let Some((hours, usage)) = bands.get(&0) {
        return Some((usage / hours).clamp(0.0, aggregate));
    }
    let means = bands
        .iter()
        .filter_map(|(workers_x2, (hours, usage))| {
            (*hours > 0.0).then_some((f64::from(*workers_x2) / 2.0, usage / hours))
        })
        .collect::<Vec<_>>();
    let mut slopes = Vec::new();
    for left in 0..means.len() {
        for right in (left + 1)..means.len() {
            let dx = means[right].0 - means[left].0;
            if dx != 0.0 {
                let slope = (means[right].1 - means[left].1) / dx;
                if slope.is_finite() && slope > 0.0 {
                    slopes.push(slope);
                }
            }
        }
    }
    if slopes.is_empty() {
        return None;
    }
    slopes.sort_by(f64::total_cmp);
    let slope = slopes[slopes.len() / 2];
    let mut intercepts = means
        .iter()
        .map(|(workers, rate)| rate - slope * workers)
        .filter(|value| value.is_finite())
        .collect::<Vec<_>>();
    intercepts.sort_by(f64::total_cmp);
    Some(intercepts[intercepts.len() / 2].clamp(0.0, aggregate))
}

fn is_weekly_window(duration_minutes: Option<u64>) -> bool {
    duration_minutes.is_some_and(|minutes| minutes >= 6 * 24 * 60)
}

/// §9.4/§9.8 two-point burn-rate estimator: the change in `used_fraction`
/// per worker per hour between two same-generation samples.
///
/// Callers must only invoke this with a `sample` that already passed the
/// same-generation, minimum-sample-age, non-negative-delta, and
/// `workers > 0` checks (see the `prior.windows.get(...).filter(...)` call
/// site) -- those preconditions are asserted in debug builds, not
/// re-validated here.
///
/// The v0.1 baseline is this plain two-point ratio; the exact statistical
/// upgrade (robust regression, an explicit quantization-interval model, ...)
/// is deferred pending observation-mode evidence (§21). What this function
/// guarantees unconditionally, per §9.8, is the one property that does not
/// need that evidence: provider utilization is reported as a quantized
/// percentage, so two samples reporting an equal value are *censored* --
/// consistent with any true delta in `[0, one_quantization_step)`, never
/// proof of exactly zero consumption -- and must never be reported as a
/// learned rate of zero. Returning `None` ("no usable rate") rather than
/// `Some(0.0)` makes that a structural guarantee: a caller cannot mistake
/// censored data for confirmed idleness, because a confirmed rate of
/// precisely zero is not a value this function can ever produce.
fn estimate_burn_per_worker(
    sample: &WindowSample,
    window: &QuotaWindow,
    observed_at: DateTime<Utc>,
) -> Option<f64> {
    debug_assert!(window.used_fraction >= sample.used_fraction);
    debug_assert!(sample.workers > 0);
    let elapsed_hours = observed_at
        .signed_duration_since(sample.observed_at)
        .num_milliseconds() as f64
        / 3_600_000.0;
    let per_worker =
        (window.used_fraction - sample.used_fraction) / elapsed_hours / f64::from(sample.workers);
    (per_worker.is_finite() && per_worker > 0.0).then_some(per_worker)
}

#[derive(Debug, PartialEq)]
enum BurnEstimate {
    Rate(f64),
    InsufficientHistory,
    NoObservedBurn,
}

/// A rolling baseline is opt-in per window; ordinary windows retain the
/// original two-point estimator. A new generation can use its available
/// history after two worker-hours and two reported usage increases. Reject
/// missing intervals and attribution across resets, decreases or zero-worker
/// intervals instead of guessing.
fn estimate_window_burn(
    history: Option<&std::collections::VecDeque<AggregateBurnSample>>,
    window: &QuotaWindow,
    observed_at: DateTime<Utc>,
    workers: u32,
    seconds: u64,
    stale_after_seconds: u64,
) -> BurnEstimate {
    let Some(seconds) = i64::try_from(seconds).ok() else {
        return BurnEstimate::NoObservedBurn;
    };
    let Some(stale_after) = i64::try_from(stale_after_seconds).ok() else {
        return BurnEstimate::NoObservedBurn;
    };
    let cutoff = observed_at.checked_sub_signed(Duration::seconds(seconds));
    let Some(cutoff) = cutoff else {
        return BurnEstimate::NoObservedBurn;
    };
    let Some(history) = history else {
        return BurnEstimate::InsufficientHistory;
    };
    let generation_start = history
        .iter()
        .position(|sample| same_reset_generation(sample.resets_at, window.resets_at))
        .unwrap_or(history.len());
    let Some(first_sample) = history.get(generation_start) else {
        return BurnEstimate::InsufficientHistory;
    };
    // A publisher outage can leave old samples from this same generation in
    // the ring. Start after the most recent stale gap; never bridge it when
    // attributing usage to worker-hours.
    let mut segment_start = generation_start;
    let mut previous_at = first_sample.observed_at;
    for (index, sample) in history.iter().enumerate().skip(generation_start + 1) {
        if sample.observed_at.signed_duration_since(previous_at) > Duration::seconds(stale_after) {
            segment_start = index;
        }
        previous_at = sample.observed_at;
    }
    if observed_at.signed_duration_since(previous_at) > Duration::seconds(stale_after) {
        return BurnEstimate::InsufficientHistory;
    }
    let first_sample = &history[segment_start];
    let full_window = first_sample.observed_at <= cutoff;
    let first = if full_window {
        history
            .iter()
            .enumerate()
            .skip(segment_start)
            .rfind(|(_, sample)| sample.observed_at <= cutoff)
            .map_or(segment_start, |(index, _)| index)
    } else {
        segment_start
    };
    let current = AggregateBurnSample {
        observed_at,
        used_fraction: window.used_fraction,
        resets_at: window.resets_at,
        governed_workers: workers,
    };
    let samples = history.iter().skip(first).chain(std::iter::once(&current));
    let mut previous: Option<&AggregateBurnSample> = None;
    let mut burned = 0.0;
    let mut worker_hours = 0.0;
    let mut usage_steps = 0;
    for next in samples {
        if !same_reset_generation(next.resets_at, window.resets_at) {
            return BurnEstimate::NoObservedBurn;
        }
        if let Some(prior) = previous {
            let elapsed = next.observed_at.signed_duration_since(prior.observed_at);
            if elapsed < Duration::zero()
                || elapsed > Duration::seconds(stale_after)
                || next.used_fraction < prior.used_fraction
                || prior.governed_workers == 0
            {
                return BurnEstimate::NoObservedBurn;
            }
            let delta = next.used_fraction - prior.used_fraction;
            usage_steps += u32::from(delta > 0.0);
            burned += delta;
            worker_hours +=
                elapsed.num_milliseconds() as f64 / 3_600_000.0 * f64::from(prior.governed_workers);
        }
        previous = Some(next);
    }
    if !full_window && worker_hours < 2.0 {
        return BurnEstimate::InsufficientHistory;
    }
    if burned <= 0.0 {
        return BurnEstimate::NoObservedBurn;
    }
    if !full_window && usage_steps < 2 {
        return BurnEstimate::InsufficientHistory;
    }
    let rate = burned / worker_hours;
    if rate.is_finite() && rate > 0.0 {
        BurnEstimate::Rate(rate)
    } else {
        BurnEstimate::NoObservedBurn
    }
}

fn workers_for_rate(required_rate: f64, per_worker_rate: f64) -> u32 {
    let ratio = required_rate / per_worker_rate;
    if !ratio.is_finite() {
        return u32::MAX;
    }
    let rounded = ratio.round();
    let workers = if (ratio - rounded).abs() < 1e-9 {
        rounded
    } else {
        ratio.ceil()
    };
    workers.max(0.0).min(f64::from(u32::MAX)) as u32
}

fn apply_step_limits(desired: u32, current: u32, config: &AccountConfig) -> u32 {
    let fleet = &config.fleet;
    let bounded = desired.clamp(fleet.min_workers, fleet.max_workers);
    let stepped = if bounded > current {
        bounded.min(current.saturating_add(fleet.max_scale_up_per_cycle))
    } else {
        bounded.max(current.saturating_sub(fleet.max_scale_down_per_cycle))
    };
    // A zero-sized step cap combined with `current` already sitting outside
    // [min_workers, max_workers] (e.g. after a fleet reconfiguration lowered
    // max_workers or raised min_workers below/above the live worker count)
    // would otherwise leave `stepped` outside the fleet bounds indefinitely.
    // The bounds invariant is unconditional (§17.2); re-clamping here is what
    // makes it hold even in that edge case, without weakening the step cap in
    // the ordinary case where `current` is already within bounds.
    stepped.clamp(fleet.min_workers, fleet.max_workers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::*;
    use crate::model::{QuotaWindow, ResetCredit, ResetCreditsSnapshot};
    use crate::state::{AggregateBurnSample, WindowSample};
    use chrono::Duration;
    use std::collections::{BTreeMap, VecDeque};

    fn account() -> AccountConfig {
        AccountConfig {
            source: SourceConfig::NormalizedFile { path: "x".into() },
            fleet: FleetConfig {
                min_workers: 0,
                max_workers: 10,
                bootstrap_workers: 1,
                max_scale_up_per_cycle: 10,
                max_scale_down_per_cycle: 10,
                observer: Some(WorkerObserverConfig::Static { workers: 4 }),
                actuator: ActuatorConfig::None,
                observer_reconciliation: ObserverReconciliation::default(),
                hosts: None,
                takeover: Vec::new(),
                takeover_helper: None,
            },
            utilization: UtilizationConfig {
                target_utilization: Some(0.9),
                reserve_fraction: None,
                strategy: Strategy::LinearToReset,
                stale_after_seconds: 900,
                stale_behavior: StaleBehavior::Hold,
                minimum_sample_seconds: 60,
                backpressure: None,
                zai_saturation: None,
                windows: BTreeMap::new(),
            },
            banked_resets: BankedResetConfig::default(),
        }
    }

    #[test]
    fn rolling_burn_paces_quantized_weekly_and_preserves_short_guard() {
        let now = Utc::now();
        let reset = now + Duration::hours(46);
        let mut cfg = account();
        cfg.utilization.target_utilization = Some(0.85);
        cfg.utilization.windows.insert(
            "weekly".into(),
            WindowPolicy {
                burn_rate_window_seconds: Some(86400),
                ..Default::default()
            },
        );
        let mut prior = AccountState::default();
        let mut history = VecDeque::new();
        for index in 0..=288 {
            history.push_back(AggregateBurnSample {
                observed_at: now - Duration::minutes(1440 - index * 5),
                used_fraction: 0.41 + ((index * 14 / 288) as f64) / 100.0,
                resets_at: reset,
                governed_workers: 1,
            });
        }
        prior
            .aggregate_burn_history
            .insert("weekly".into(), history.clone());
        prior.windows.insert(
            "weekly".into(),
            WindowSample {
                observed_at: now - Duration::seconds(30),
                used_fraction: 0.55,
                resets_at: reset,
                workers: 1,
            },
        );
        let weekly = QuotaWindow {
            id: "weekly".into(),
            used_fraction: 0.55,
            resets_at: reset,
            reached: false,
            duration_minutes: None,
        };
        let mut snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![weekly.clone()],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let decision = evaluate("acct", &cfg, &snapshot, &prior, 1, now).unwrap();
        assert_eq!(decision.desired_workers, 2);
        cfg.utilization.windows.clear();
        assert_eq!(
            evaluate("acct", &cfg, &snapshot, &prior, 1, now)
                .unwrap()
                .desired_workers,
            1
        );
        cfg.utilization.windows.insert(
            "weekly".into(),
            WindowPolicy {
                burn_rate_window_seconds: Some(86400),
                ..Default::default()
            },
        );
        snapshot.windows.push(QuotaWindow {
            id: "short".into(),
            used_fraction: 0.85,
            resets_at: now + Duration::hours(2),
            reached: false,
            duration_minutes: None,
        });
        assert_eq!(
            evaluate("acct", &cfg, &snapshot, &prior, 1, now)
                .unwrap()
                .desired_workers,
            0
        );
        for mode in ["reset", "decrease", "zero_workers", "flat"] {
            let mut samples = history.clone();
            match mode {
                "reset" => samples[100].resets_at -= Duration::days(7),
                "decrease" => samples[100].used_fraction = 0.1,
                "zero_workers" => samples[100].governed_workers = 0,
                "flat" => {
                    for sample in &mut samples {
                        sample.used_fraction = 0.55;
                    }
                }
                _ => unreachable!(),
            }
            assert_eq!(
                estimate_window_burn(Some(&samples), &weekly, now, 1, 86400, 900),
                BurnEstimate::NoObservedBurn,
                "{mode}"
            );
        }
        let mut after_gap = history.clone();
        for _ in 0..3 {
            after_gap.remove(1);
        }
        assert!(matches!(
            estimate_window_burn(Some(&after_gap), &weekly, now, 1, 86400, 900),
            BurnEstimate::Rate(_)
        ));
        let mut recent_gap = history.clone();
        for _ in 0..4 {
            recent_gap.pop_back();
        }
        assert_eq!(
            estimate_window_burn(Some(&recent_gap), &weekly, now, 1, 86400, 900),
            BurnEstimate::InsufficientHistory
        );
        history.pop_front();
        assert!(matches!(
            estimate_window_burn(Some(&history), &weekly, now, 1, 86400, 900),
            BurnEstimate::Rate(_)
        ));
    }

    #[test]
    fn restarted_weekly_history_scales_once_then_holds_for_flat_or_short_history() {
        let now = Utc::now();
        let reset = now + Duration::hours(83);
        let mut cfg = account();
        cfg.fleet.max_workers = 6;
        cfg.fleet.max_scale_up_per_cycle = 1;
        cfg.utilization.target_utilization = Some(0.85);
        let mut prior = AccountState::default();
        let mut windows = Vec::new();
        for id in ["seven_day", "weekly_all"] {
            cfg.utilization.windows.insert(
                id.into(),
                WindowPolicy {
                    burn_rate_window_seconds: Some(86400),
                    ..Default::default()
                },
            );
            let mut history: VecDeque<_> = (0..96)
                .map(|index| AggregateBurnSample {
                    observed_at: now - Duration::minutes((96 - index) * 5),
                    used_fraction: match index {
                        0..24 => 0.28,
                        24..60 => 0.29,
                        60..90 => 0.30,
                        _ => 0.31,
                    },
                    resets_at: reset,
                    governed_workers: 2,
                })
                .collect();
            history.push_front(AggregateBurnSample {
                observed_at: now - Duration::days(5),
                used_fraction: 0.56,
                resets_at: reset - Duration::days(7),
                governed_workers: 2,
            });
            history.insert(
                1,
                AggregateBurnSample {
                    observed_at: now - Duration::days(2),
                    used_fraction: 0.10,
                    resets_at: reset,
                    governed_workers: 2,
                },
            );
            prior.aggregate_burn_history.insert(id.into(), history);
            prior.windows.insert(
                id.into(),
                WindowSample {
                    observed_at: now - Duration::minutes(5),
                    used_fraction: 0.31,
                    resets_at: reset,
                    workers: 2,
                },
            );
            windows.push(QuotaWindow {
                id: id.into(),
                used_fraction: 0.31,
                resets_at: reset,
                duration_minutes: Some(10_080),
                reached: false,
            });
        }
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows,
            eligible_backlog_capacity: Some(8),
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let decision = evaluate("acct", &cfg, &snapshot, &prior, 2, now).unwrap();
        assert_eq!(decision.desired_workers, 3); // one-worker step from a four-worker pace
        for window in &decision.windows {
            assert_eq!(window.reason, "paced_to_reset");
            assert_eq!(window.desired_workers, 4);
            assert!(window.observed_burn_per_worker_hour.unwrap() > 0.001);
        }

        let mut flat = prior.clone();
        for history in flat.aggregate_burn_history.values_mut() {
            for sample in history {
                sample.used_fraction = 0.31;
            }
        }
        let decision = evaluate("acct", &cfg, &snapshot, &flat, 2, now).unwrap();
        assert_eq!(decision.desired_workers, 2);
        assert!(decision
            .windows
            .iter()
            .all(|w| w.reason == "no_observed_burn"));

        let mut one_step = prior.clone();
        for history in one_step.aggregate_burn_history.values_mut() {
            for sample in history.iter_mut().filter(|s| s.resets_at == reset) {
                sample.used_fraction = 0.30;
            }
        }
        let decision = evaluate("acct", &cfg, &snapshot, &one_step, 2, now).unwrap();
        assert_eq!(decision.desired_workers, 2);
        assert!(decision
            .windows
            .iter()
            .all(|w| w.reason == "insufficient_burn_history"));

        let mut short = prior;
        for history in short.aggregate_burn_history.values_mut() {
            history.retain(|sample| sample.observed_at >= now - Duration::minutes(10));
            history.front_mut().unwrap().used_fraction = 0.29;
            history.back_mut().unwrap().used_fraction = 0.30;
        }
        let decision = evaluate("acct", &cfg, &snapshot, &short, 2, now).unwrap();
        assert_eq!(decision.desired_workers, 2);
        assert!(decision
            .windows
            .iter()
            .all(|w| w.reason == "insufficient_burn_history"));

        for history in short.aggregate_burn_history.values_mut() {
            for sample in history {
                sample.used_fraction = 0.31;
            }
        }
        let decision = evaluate("acct", &cfg, &snapshot, &short, 2, now).unwrap();
        assert_eq!(decision.desired_workers, 2);
        assert!(decision
            .windows
            .iter()
            .all(|w| w.reason == "insufficient_burn_history"));
    }

    fn add_banked_burn_history(
        prior: &mut AccountState,
        now: DateTime<Utc>,
        resets_at: DateTime<Utc>,
        final_used_fraction: f64,
        exogenous_per_hour: f64,
        governed_per_worker_hour: f64,
    ) {
        let baseline =
            final_used_fraction - 25.0 * exogenous_per_hour - 12.0 * governed_per_worker_hour;
        let points = [
            (-25, baseline, 0),
            (-13, baseline + 12.0 * exogenous_per_hour, 0),
            (-12, baseline + 13.0 * exogenous_per_hour, 1),
            (
                -1,
                baseline + 24.0 * exogenous_per_hour + 11.0 * governed_per_worker_hour,
                1,
            ),
        ];
        prior.aggregate_burn_history.insert(
            "codex.secondary".to_owned(),
            points
                .into_iter()
                .map(
                    |(hours, used_fraction, governed_workers)| AggregateBurnSample {
                        observed_at: now + Duration::hours(hours),
                        used_fraction,
                        resets_at,
                        governed_workers,
                    },
                )
                .collect::<VecDeque<_>>(),
        );
    }

    #[test]
    fn chooses_most_conservative_window() {
        let now = Utc::now();
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![
                QuotaWindow {
                    id: "five_hour".into(),
                    used_fraction: 0.2,
                    resets_at: now + Duration::hours(2),
                    duration_minutes: Some(300),
                    reached: false,
                },
                QuotaWindow {
                    id: "weekly".into(),
                    used_fraction: 0.9,
                    resets_at: now + Duration::days(2),
                    duration_minutes: Some(10080),
                    reached: false,
                },
            ],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let decision = evaluate(
            "test",
            &account(),
            &snapshot,
            &AccountState::default(),
            4,
            now,
        )
        .unwrap();
        assert_eq!(decision.desired_workers, 0);
        assert_eq!(decision.binding_window.as_deref(), Some("weekly"));
    }

    #[test]
    fn pool_evaluation_with_no_unowned_workers_equals_plain_evaluation() {
        let now = Utc::now();
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction: 0.9,
                resets_at: now + Duration::days(2),
                duration_minutes: Some(10080),
                reached: false,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let plain = evaluate("t", &account(), &snapshot, &AccountState::default(), 4, now).unwrap();
        let pooled = evaluate_pool(
            "t",
            &account(),
            &snapshot,
            &AccountState::default(),
            4,
            0,
            now,
        )
        .unwrap();
        assert_eq!(pooled.desired_workers, plain.desired_workers);
        assert_eq!(pooled.current_workers, plain.current_workers);
        assert_eq!(pooled.unowned_workers, 0);
        assert_eq!(pooled.desired_total, None);
    }

    #[test]
    fn a_floor_at_or_above_target_yields_zero_elastic_workers_not_a_negative_count() {
        let now = Utc::now();
        // Weekly is past target, so the pool wants its minimum. With 3 roster
        // workers already running, the elastic tier must drop to zero and the
        // governor must not try to stop the roster to get below the floor.
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction: 0.99,
                resets_at: now + Duration::days(2),
                duration_minutes: Some(10080),
                reached: true,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let decision = evaluate_pool(
            "t",
            &account(),
            &snapshot,
            &AccountState::default(),
            2,
            3,
            now,
        )
        .unwrap();
        assert_eq!(decision.unowned_workers, 3);
        assert_eq!(decision.current_workers, 2);
        assert_eq!(decision.desired_total, Some(3));
        assert_eq!(decision.desired_workers, 0);
    }

    #[test]
    fn elastic_ceiling_bounds_only_the_elastic_tier() {
        let now = Utc::now();
        let mut config = account();
        config.fleet.max_workers = 2;
        config.fleet.max_scale_up_per_cycle = 10;
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction: 0.0,
                resets_at: now + Duration::days(2),
                duration_minutes: Some(10080),
                reached: false,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        for unowned in [0_u32, 1, 5, 20] {
            let decision = evaluate_pool(
                "t",
                &config,
                &snapshot,
                &AccountState::default(),
                0,
                unowned,
                now,
            )
            .unwrap();
            assert!(
                decision.desired_workers <= config.fleet.max_workers,
                "unowned={unowned}: {} > max",
                decision.desired_workers
            );
        }
    }

    #[test]
    fn stale_decision_has_no_binding_window() {
        let now = Utc::now();
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now - Duration::hours(1),
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction: 0.1,
                resets_at: now + Duration::days(2),
                duration_minutes: None,
                reached: false,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let decision = evaluate(
            "test",
            &account(),
            &snapshot,
            &AccountState::default(),
            3,
            now,
        )
        .unwrap();
        assert!(decision.stale);
        assert_eq!(decision.binding_window, None);
    }

    #[test]
    fn binding_window_ties_favor_the_first_window_in_snapshot_order() {
        let now = Utc::now();
        let mut config = account();
        config.utilization.strategy = Strategy::CeilingOnly;
        config.utilization.target_utilization = Some(0.9);
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![
                QuotaWindow {
                    id: "first_at_target".into(),
                    used_fraction: 1.0,
                    resets_at: now + Duration::hours(2),
                    duration_minutes: Some(300),
                    reached: false,
                },
                QuotaWindow {
                    id: "second_at_target".into(),
                    used_fraction: 1.0,
                    resets_at: now + Duration::days(2),
                    duration_minutes: Some(10_080),
                    reached: false,
                },
            ],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let decision =
            evaluate("test", &config, &snapshot, &AccountState::default(), 4, now).unwrap();
        // Both windows tie at fleet.min_workers (target_reached); the first
        // window in snapshot order wins the tie.
        assert_eq!(decision.binding_window.as_deref(), Some("first_at_target"));
    }

    #[test]
    fn learns_per_worker_burn_and_paces() {
        let now = Utc::now();
        let reset = now + Duration::hours(8);
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction: 0.5,
                resets_at: reset,
                duration_minutes: None,
                reached: false,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let mut prior = AccountState::default();
        prior.windows.insert(
            "weekly".into(),
            WindowSample {
                observed_at: now - Duration::hours(1),
                used_fraction: 0.4,
                resets_at: reset,
                workers: 2,
            },
        );
        let decision = evaluate("test", &account(), &snapshot, &prior, 2, now).unwrap();
        assert_eq!(decision.desired_workers, 1);
        assert_eq!(decision.windows[0].reason, "paced_to_reset");
    }

    /// Regression for the live 2026-10-08 incident: the Anthropic usage API
    /// computes `resets_at` dynamically per request, so two real polls of
    /// the *same* reset generation return sub-second-different timestamps
    /// (observed live: `.051247Z`, `.130047Z`, `.995687Z`, ... across
    /// consecutive polls). Before `same_reset_generation` replaced exact
    /// `DateTime` equality, this prior sample's `resets_at` (300ms off from
    /// the current window's) would never match, pacing would never leave
    /// `learning_burn_rate`, and this is exactly why: every existing test
    /// up to this one used a byte-identical `resets_at` literal, which
    /// can't exercise the real API's jitter at all.
    #[test]
    fn learns_per_worker_burn_and_paces_despite_resets_at_jitter() {
        let now = Utc::now();
        let reset = now + Duration::hours(8);
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction: 0.5,
                resets_at: reset,
                duration_minutes: None,
                reached: false,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let mut prior = AccountState::default();
        prior.windows.insert(
            "weekly".into(),
            WindowSample {
                observed_at: now - Duration::hours(1),
                used_fraction: 0.4,
                // Same real generation, jittered by well under the
                // tolerance -- not the byte-identical value every other
                // test in this file uses.
                resets_at: reset + Duration::milliseconds(300),
                workers: 2,
            },
        );
        let decision = evaluate("test", &account(), &snapshot, &prior, 2, now).unwrap();
        assert_eq!(decision.desired_workers, 1);
        assert_eq!(decision.windows[0].reason, "paced_to_reset");
    }

    /// The jitter tolerance must not be so wide that a genuinely different
    /// generation gets treated as the same one. A real reset is always
    /// hours away, so even a generous multi-minute gap must still count as
    /// a different generation and fall back to learning, not pace off a
    /// stale prior-generation sample.
    #[test]
    fn a_genuinely_different_generation_is_not_treated_as_jitter() {
        let now = Utc::now();
        let reset = now + Duration::hours(8);
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction: 0.5,
                resets_at: reset,
                duration_minutes: None,
                reached: false,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let mut prior = AccountState::default();
        prior.windows.insert(
            "weekly".into(),
            WindowSample {
                observed_at: now - Duration::hours(1),
                used_fraction: 0.9,
                // A different generation (the prior reset), far outside the
                // jitter tolerance -- must not be mistaken for the same one.
                resets_at: reset - Duration::hours(1),
                workers: 2,
            },
        );
        let decision = evaluate("test", &account(), &snapshot, &prior, 2, now).unwrap();
        assert_eq!(decision.windows[0].reason, "learning_burn_rate");
    }

    #[test]
    fn stale_data_never_scales_up() {
        let now = Utc::now();
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now - Duration::hours(1),
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction: 0.1,
                resets_at: now + Duration::days(2),
                duration_minutes: None,
                reached: false,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let decision = evaluate(
            "test",
            &account(),
            &snapshot,
            &AccountState::default(),
            3,
            now,
        )
        .unwrap();
        assert_eq!(decision.desired_workers, 3);
        assert!(decision.stale);
    }

    #[test]
    fn bootstraps_an_empty_fleet_to_learn_burn() {
        let now = Utc::now();
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction: 0.1,
                resets_at: now + Duration::days(2),
                duration_minutes: None,
                reached: false,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let decision = evaluate(
            "test",
            &account(),
            &snapshot,
            &AccountState::default(),
            0,
            now,
        )
        .unwrap();
        assert_eq!(decision.desired_workers, 1);
        assert_eq!(decision.windows[0].reason, "bootstrap_burn_rate");
    }

    // --- §9.8: estimate_burn_per_worker cannot learn a zero rate from
    // censored (quantized) data ---

    #[test]
    fn estimate_burn_per_worker_never_reports_a_learned_zero_rate_for_a_censored_delta() {
        let now = Utc::now();
        let resets_at = now + Duration::hours(4);
        let sample = WindowSample {
            observed_at: now - Duration::hours(1),
            used_fraction: 0.42,
            resets_at,
            workers: 3,
        };
        // Identical to the prior sample: consistent with any true delta in
        // [0, one_quantization_step), not proof of exactly zero consumption.
        let window = QuotaWindow {
            id: "weekly".into(),
            used_fraction: 0.42,
            resets_at,
            duration_minutes: Some(10_080),
            reached: false,
        };
        assert_eq!(estimate_burn_per_worker(&sample, &window, now), None);
    }

    #[test]
    fn estimate_burn_per_worker_reports_the_expected_rate_for_a_real_delta() {
        let now = Utc::now();
        let resets_at = now + Duration::hours(4);
        let sample = WindowSample {
            observed_at: now - Duration::hours(2),
            used_fraction: 0.25,
            resets_at,
            workers: 2,
        };
        let window = QuotaWindow {
            id: "weekly".into(),
            used_fraction: 0.75,
            resets_at,
            duration_minutes: Some(10_080),
            reached: false,
        };
        // (0.75 - 0.25) / 2h / 2 workers = 0.125 per worker per hour.
        assert_eq!(estimate_burn_per_worker(&sample, &window, now), Some(0.125));
    }

    #[test]
    fn censored_zero_delta_holds_without_learning_a_zero_rate() {
        let now = Utc::now();
        let reset = now + Duration::hours(8);
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction: 0.5,
                resets_at: reset,
                duration_minutes: None,
                reached: false,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let mut prior = AccountState::default();
        prior.windows.insert(
            "weekly".into(),
            WindowSample {
                observed_at: now - Duration::hours(1),
                used_fraction: 0.5,
                resets_at: reset,
                workers: 2,
            },
        );
        let decision = evaluate("test", &account(), &snapshot, &prior, 2, now).unwrap();
        assert_eq!(decision.windows[0].reason, "no_observed_burn");
        assert_eq!(decision.windows[0].observed_burn_per_worker_hour, None);
        assert_eq!(decision.desired_workers, 2);
    }

    #[test]
    fn censored_zero_delta_at_zero_workers_holds_at_zero_per_plan_9_4() {
        let now = Utc::now();
        let reset = now + Duration::hours(8);
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction: 0.5,
                resets_at: reset,
                duration_minutes: None,
                reached: false,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let mut prior = AccountState::default();
        prior.windows.insert(
            "weekly".into(),
            WindowSample {
                observed_at: now - Duration::hours(1),
                used_fraction: 0.5,
                resets_at: reset,
                workers: 2,
            },
        );
        // §9.4: "a zero observed delta holds because quantized percentages
        // do not prove zero consumption" -- unconditionally, even though a
        // *missing* sample at zero workers would instead bootstrap.
        let decision = evaluate("test", &account(), &snapshot, &prior, 0, now).unwrap();
        assert_eq!(decision.windows[0].reason, "no_observed_burn");
        assert_eq!(decision.desired_workers, 0);
    }

    #[test]
    fn banked_reset_enforces_two_times_weekly_pace() {
        let now = Utc::now();
        let reset = now + Duration::days(6);
        let mut config = account();
        config.banked_resets.enabled = true;
        config.fleet.max_workers = 20;
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "codex.secondary".into(),
                used_fraction: 0.30,
                resets_at: reset,
                duration_minutes: Some(10_080),
                reached: false,
            }],
            eligible_backlog_capacity: Some(20),
            reset_credits: Some(ResetCreditsSnapshot {
                available_count: 1,
                credits: None,
            }),
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let mut prior = AccountState::default();
        add_banked_burn_history(&mut prior, now, reset, 0.30, 0.001, 0.01);
        prior.windows.insert(
            "codex.secondary".into(),
            WindowSample {
                observed_at: now - Duration::hours(1),
                used_fraction: 0.29,
                resets_at: reset,
                workers: 1,
            },
        );

        let decision = evaluate("test", &config, &snapshot, &prior, 1, now).unwrap();
        let banked = decision.banked_resets.unwrap();
        assert_eq!(decision.windows[0].target_utilization, 1.0);
        assert_eq!(banked.reason, "minimum_banked_reset_pace");
        assert_eq!(banked.desired_workers, 2);
        assert_eq!(decision.desired_workers, 2);

        let no_backlog_signal = QuotaSnapshot {
            demand_summary: None,
            eligible_backlog_capacity: None,
            ..snapshot.clone()
        };
        let held = evaluate("test", &config, &no_backlog_signal, &prior, 1, now).unwrap();
        assert_eq!(held.desired_workers, 1);
        assert_eq!(
            held.banked_resets.unwrap().eligible_backlog_capacity,
            1,
            "without a backlog signal the current fleet size is the scale-up cap"
        );

        let one_worker_backlog = QuotaSnapshot {
            demand_summary: None,
            eligible_backlog_capacity: Some(1),
            ..snapshot
        };
        let capped = evaluate("test", &config, &one_worker_backlog, &prior, 1, now).unwrap();
        let capped_banked = capped.banked_resets.unwrap();
        assert_eq!(capped.desired_workers, 1);
        assert_eq!(capped_banked.eligible_backlog_capacity, 1);
        assert!(!capped_banked.feasible);
    }

    fn full_speed_fixture(now: DateTime<Utc>) -> (AccountConfig, QuotaSnapshot) {
        let mut config = account();
        config.banked_resets.enabled = true;
        config.banked_resets.full_speed = true;
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "codex.secondary".into(),
                used_fraction: 0.3,
                resets_at: now + Duration::days(6),
                duration_minutes: Some(10_080),
                reached: false,
            }],
            eligible_backlog_capacity: Some(8),
            reset_credits: Some(ResetCreditsSnapshot {
                available_count: 1,
                credits: None,
            }),
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        (config, snapshot)
    }

    #[test]
    fn full_speed_banked_reset_targets_work_without_burn_learning() {
        let now = Utc::now();
        let (config, mut snapshot) = full_speed_fixture(now);
        for (capacity, expected) in [(Some(8), 8), (Some(100), 10), (Some(2), 2), (None, 3)] {
            snapshot.eligible_backlog_capacity = capacity;
            let decision =
                evaluate("test", &config, &snapshot, &AccountState::default(), 3, now).unwrap();
            assert_eq!(decision.desired_workers, expected, "capacity={capacity:?}");
            let plan = decision.banked_resets.unwrap();
            assert_eq!(plan.desired_workers, expected);
            assert_eq!(
                plan.reason,
                if capacity.is_some() {
                    "full_speed_banked_reset_work"
                } else {
                    "full_speed_banked_reset_capacity_unknown"
                }
            );
            assert!(plan.aggregate_burn_per_hour.is_none());
            assert!(plan.governed_worker_burn_per_hour.is_none());
            assert!(plan.exogenous_burn_per_hour.is_none());
            assert!(plan.max_feasible_burn_per_hour.is_none());
            assert!(!plan.feasible);
        }
        // Even a measured split suggesting much slower pacing does not
        // reduce a productive full-speed target.
        snapshot.eligible_backlog_capacity = Some(8);
        let mut prior = AccountState::default();
        add_banked_burn_history(
            &mut prior,
            now,
            snapshot.windows[0].resets_at,
            0.3,
            0.001,
            0.01,
        );
        let decision = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
        assert_eq!(decision.desired_workers, 8);
        assert!(decision
            .banked_resets
            .unwrap()
            .max_feasible_burn_per_hour
            .is_some());
        // A positive aggregate rate at one fixed worker count still cannot
        // identify the split. Full speed must not fabricate feasibility.
        prior.aggregate_burn_history.insert(
            "codex.secondary".into(),
            [(-25, 0.05), (-12, 0.18), (-1, 0.29)]
                .into_iter()
                .map(|(hours, used_fraction)| AggregateBurnSample {
                    observed_at: now + Duration::hours(hours),
                    used_fraction,
                    resets_at: snapshot.windows[0].resets_at,
                    governed_workers: 3,
                })
                .collect(),
        );
        let decision = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
        assert_eq!(decision.desired_workers, 8);
        let plan = decision.banked_resets.unwrap();
        assert!(plan.aggregate_burn_per_hour.is_some());
        assert!(plan.governed_worker_burn_per_hour.is_none());
        assert!(plan.exogenous_burn_per_hour.is_none());
        assert!(plan.max_feasible_burn_per_hour.is_none());
        assert!(!plan.feasible);
    }

    #[test]
    fn ordinary_pacing_is_bounded_by_ready_work_even_with_spare_quota() {
        let now = Utc::now();
        let (mut config, mut snapshot) = full_speed_fixture(now);
        config.banked_resets.enabled = false;
        config.utilization.strategy = Strategy::CeilingOnly;
        config.fleet.min_workers = 2;
        config.fleet.max_scale_down_per_cycle = 1;
        let prior = AccountState::default();
        for capacity in [0, 1, 3] {
            snapshot.eligible_backlog_capacity = Some(capacity);
            let decision = evaluate("anthropic", &config, &snapshot, &prior, 0, now).unwrap();
            assert_eq!(decision.desired_workers, capacity);
        }
        snapshot.eligible_backlog_capacity = Some(0);
        let draining = evaluate("anthropic", &config, &snapshot, &prior, 5, now).unwrap();
        assert_eq!(draining.desired_workers, 4);
        // Adapter query failure marks the combined observation incomplete.
        snapshot.eligible_backlog_capacity = None;
        snapshot.fresh = false;
        assert_eq!(
            evaluate("anthropic", &config, &snapshot, &prior, 0, now)
                .unwrap()
                .desired_workers,
            0
        );
    }

    #[test]
    fn full_speed_banked_reset_respects_steps_and_drains_without_work() {
        let now = Utc::now();
        let (mut config, mut snapshot) = full_speed_fixture(now);
        config.fleet.max_scale_up_per_cycle = 2;
        config.fleet.max_scale_down_per_cycle = 1;
        let prior = AccountState::default();
        let up = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
        assert_eq!(up.desired_workers, 5);
        snapshot.eligible_backlog_capacity = Some(0);
        for current in (0..=3).rev() {
            let down = evaluate("test", &config, &snapshot, &prior, current, now).unwrap();
            assert_eq!(down.banked_resets.unwrap().desired_workers, 0);
            assert_eq!(down.desired_workers, current.saturating_sub(1));
        }
        // Missing capacity cannot bootstrap productive work from zero.
        snapshot.eligible_backlog_capacity = None;
        assert_eq!(
            evaluate("test", &config, &snapshot, &prior, 0, now)
                .unwrap()
                .desired_workers,
            0
        );
        config.fleet.min_workers = 2;
        assert_eq!(
            evaluate("test", &config, &snapshot, &prior, 0, now)
                .unwrap()
                .desired_workers,
            0,
            "missing work evidence cannot bootstrap to a reconfigured minimum"
        );
        for capacity in [0, 1] {
            snapshot.eligible_backlog_capacity = Some(capacity);
            let decision = evaluate("test", &config, &snapshot, &prior, 0, now).unwrap();
            assert_eq!(
                decision.desired_workers, capacity,
                "a configured minimum cannot start workers without productive work"
            );
        }
        snapshot.eligible_backlog_capacity = Some(0);
        let draining = evaluate("test", &config, &snapshot, &prior, 5, now).unwrap();
        assert_eq!(draining.desired_workers, 4);
    }

    #[test]
    fn full_speed_pool_capacity_includes_the_unowned_worker_floor() {
        let now = Utc::now();
        let (mut config, mut snapshot) = full_speed_fixture(now);
        config.fleet.max_workers = 12;
        config.fleet.max_scale_up_per_cycle = 3;
        config.fleet.max_scale_down_per_cycle = 1;
        let prior = AccountState::default();
        for (capacity, owned, expected_owned, expected_total) in
            [(1, 0, 0, 1), (4, 0, 3, 4), (1_000, 10, 12, 13)]
        {
            snapshot.eligible_backlog_capacity = Some(capacity);
            let decision =
                evaluate_pool("test", &config, &snapshot, &prior, owned, 1, now).unwrap();
            assert_eq!(decision.current_workers, owned);
            assert_eq!(decision.unowned_workers, 1);
            assert_eq!(decision.desired_workers, expected_owned);
            assert_eq!(decision.desired_total, Some(expected_total));
            assert!(decision.desired_workers <= config.fleet.max_workers);
            assert!(decision.desired_workers <= owned + config.fleet.max_scale_up_per_cycle);
        }
        snapshot.eligible_backlog_capacity = Some(1);
        let draining = evaluate_pool("test", &config, &snapshot, &prior, 3, 1, now).unwrap();
        assert_eq!(draining.desired_workers, 2);
        assert_eq!(draining.desired_total, Some(3));
    }

    #[test]
    fn full_speed_banked_reset_requires_opt_in_credits_and_weekly_window() {
        let now = Utc::now();
        let (mut config, snapshot) = full_speed_fixture(now);
        let prior = AccountState::default();
        config.banked_resets.full_speed = false;
        let normal = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
        assert_eq!(normal.desired_workers, 3);
        assert_eq!(
            normal.banked_resets.unwrap().reason,
            "learning_banked_reset_24h_burn_rate"
        );
        config.banked_resets.full_speed = true;
        for credits in [
            None,
            Some(ResetCreditsSnapshot {
                available_count: 0,
                credits: None,
            }),
        ] {
            let mut no_credits = snapshot.clone();
            no_credits.reset_credits = credits;
            let decision = evaluate("test", &config, &no_credits, &prior, 3, now).unwrap();
            assert_eq!(decision.desired_workers, 3);
            assert!(decision.banked_resets.is_none());
        }
        config.banked_resets.enabled = false;
        let disabled = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
        assert_eq!(disabled.desired_workers, 3);
        assert!(disabled.banked_resets.is_none());
        config.banked_resets.enabled = true;
        let mut no_weekly = snapshot;
        no_weekly.windows[0].duration_minutes = Some(300);
        let decision = evaluate("test", &config, &no_weekly, &prior, 3, now).unwrap();
        assert_eq!(decision.desired_workers, 3);
        assert!(decision.banked_resets.is_none());
    }

    #[test]
    fn full_speed_banked_reset_preserves_short_window_and_refresh_guards() {
        let now = Utc::now();
        let (config, mut snapshot) = full_speed_fixture(now);
        let mut prior = AccountState::default();
        snapshot.windows.push(QuotaWindow {
            id: "five_hour".into(),
            used_fraction: 0.9,
            resets_at: now + Duration::hours(2),
            duration_minutes: Some(300),
            reached: false,
        });
        let drain = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
        assert_eq!(drain.desired_workers, 0);
        snapshot.windows[1].used_fraction = 0.2;
        snapshot.windows[1].resets_at = now;
        let hold = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
        assert_eq!(hold.desired_workers, 3);
        snapshot.windows[1].resets_at = now + Duration::hours(2);
        let learning = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
        assert_eq!(learning.windows[1].reason, "learning_burn_rate");
        assert_eq!(learning.desired_workers, 8);
        snapshot.windows[1].used_fraction = 0.8;
        prior.windows.insert(
            "five_hour".into(),
            WindowSample {
                observed_at: now - Duration::hours(1),
                used_fraction: 0.7,
                resets_at: snapshot.windows[1].resets_at,
                workers: 3,
            },
        );
        let paced = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
        assert_eq!(paced.windows[1].reason, "paced_to_reset");
        assert_eq!(paced.desired_workers, 2);
        snapshot.windows.pop();
        snapshot.windows[0].resets_at = now;
        let hold = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
        assert_eq!(hold.desired_workers, 3);
        assert_eq!(
            hold.banked_resets.unwrap().reason,
            "banked_reset_window_awaiting_refresh"
        );
    }

    #[test]
    fn full_speed_banked_reset_preserves_redemption_latch_and_stale_guards() {
        let now = Utc::now();
        let (mut config, mut snapshot) = full_speed_fixture(now);
        config.banked_resets.redeem_at_utilization = 0.8;
        config.fleet.max_scale_down_per_cycle = 1;
        let mut prior = AccountState::default();
        snapshot.windows[0].used_fraction = 0.8;
        let drain = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
        assert_eq!(drain.desired_workers, 2);
        assert!(drain.banked_resets.unwrap().manual_redemption_recommended);
        prior.record(&snapshot, 3, 2);
        snapshot.windows[0].used_fraction = 0.2;
        let latched = evaluate("test", &config, &snapshot, &prior, 2, now).unwrap();
        assert_eq!(latched.desired_workers, 1);
        assert!(latched.banked_resets.unwrap().manual_redemption_recommended);
        snapshot.windows[0].resets_at += Duration::days(7);
        let resumed = evaluate("test", &config, &snapshot, &prior, 1, now).unwrap();
        assert_eq!(resumed.desired_workers, 8);
        for stale_by_age in [false, true] {
            snapshot.fresh = stale_by_age;
            snapshot.observed_at = if stale_by_age {
                now - Duration::hours(1)
            } else {
                now
            };
            let held = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
            assert!(held.stale);
            assert_eq!(held.desired_workers, 3);
            assert!(held.banked_resets.is_none());
        }
    }

    #[test]
    fn credit_expiry_can_raise_the_banked_reset_pace() {
        let now = Utc::now();
        let reset = now + Duration::days(6);
        let mut config = account();
        config.banked_resets.enabled = true;
        config.fleet.max_workers = 20;
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "codex.secondary".into(),
                used_fraction: 0.20,
                resets_at: reset,
                duration_minutes: Some(10_080),
                reached: false,
            }],
            eligible_backlog_capacity: Some(20),
            reset_credits: Some(ResetCreditsSnapshot {
                available_count: 1,
                credits: Some(vec![ResetCredit {
                    id: "credit-1".into(),
                    reset_type: Some("weekly".into()),
                    status: "available".into(),
                    granted_at: None,
                    expires_at: Some(now + Duration::hours(24)),
                    title: None,
                    description: None,
                }]),
            }),
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let mut prior = AccountState::default();
        add_banked_burn_history(&mut prior, now, reset, 0.20, 0.001, 0.01);
        prior.windows.insert(
            "codex.secondary".into(),
            WindowSample {
                observed_at: now - Duration::hours(1),
                used_fraction: 0.19,
                resets_at: reset,
                workers: 1,
            },
        );

        let decision = evaluate("test", &config, &snapshot, &prior, 1, now).unwrap();
        let banked = decision.banked_resets.unwrap();
        assert_eq!(banked.reason, "banked_reset_expiry_pace");
        assert_eq!(banked.desired_workers, 5);
        assert_eq!(decision.desired_workers, 5);
    }

    #[test]
    fn codex_credit_replay_warns_before_expiry_and_rebases_after_out_of_cycle_reset() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        struct ReplayFixture {
            samples: Vec<AggregateBurnSample>,
        }

        fn snapshot(
            sample: &AggregateBurnSample,
            reset_credits: Option<ResetCreditsSnapshot>,
        ) -> QuotaSnapshot {
            QuotaSnapshot {
                demand_summary: None,
                observed_at: sample.observed_at,
                fresh: true,
                windows: vec![QuotaWindow {
                    id: "codex.secondary".into(),
                    used_fraction: sample.used_fraction,
                    resets_at: sample.resets_at,
                    duration_minutes: Some(10_080),
                    reached: false,
                }],
                eligible_backlog_capacity: Some(12),
                reset_credits,
                backpressure: None,
                saturation: None,
                lane_starved: None,
            }
        }

        let replay: ReplayFixture = serde_json::from_str(include_str!(
            "../tests/fixtures/codex-reset-credit-replay.json"
        ))
        .unwrap();
        let first_poll = replay
            .samples
            .iter()
            .position(|sample| sample.observed_at.to_rfc3339() == "2026-10-02T21:13:00+00:00")
            .unwrap();
        let reset_poll = replay
            .samples
            .iter()
            .position(|sample| sample.observed_at.to_rfc3339() == "2026-10-07T03:28:00+00:00")
            .unwrap();
        let mut config = account();
        config.banked_resets.enabled = true;
        config.fleet.max_workers = 12;
        let expiry_8a8b = "2026-10-05T04:19:00Z".parse::<DateTime<Utc>>().unwrap();
        let mut prior = AccountState::default();
        for sample in &replay.samples[..first_poll] {
            prior.record(
                &snapshot(sample, None),
                sample.governed_workers,
                sample.governed_workers,
            );
        }

        let first_sample = &replay.samples[first_poll];
        let first_snapshot = snapshot(
            first_sample,
            Some(ResetCreditsSnapshot {
                available_count: 1,
                credits: Some(vec![ResetCredit {
                    id: "8a8b".into(),
                    reset_type: Some("weekly".into()),
                    status: "available".into(),
                    granted_at: None,
                    expires_at: Some(expiry_8a8b),
                    title: None,
                    description: None,
                }]),
            }),
        );
        let first = evaluate(
            "codex",
            &config,
            &first_snapshot,
            &prior,
            first_sample.governed_workers,
            first_sample.observed_at,
        )
        .unwrap();
        let first_banked = first.banked_resets.as_ref().unwrap();
        assert!(first_banked.aggregate_burn_per_hour.unwrap() > 0.004);
        assert!(first_banked.aggregate_burn_per_hour.unwrap() < 0.006);
        assert_eq!(first_banked.advisories.len(), 1);
        assert_eq!(first_banked.advisories[0].credit_id, "8a8b");
        assert_eq!(
            first_banked.advisories[0].severity,
            AdvisorySeverity::Infeasible
        );
        assert!(first_banked.advisories[0].slack_hours < 0.0);
        assert!(first_banked.advisories[0]
            .required_burn_per_hour
            .is_some_and(|pace| pace > 0.02));
        assert!(first_banked.advisories[0]
            .max_feasible_burn_per_hour
            .is_some_and(|pace| pace < 0.01));
        assert!(!first_banked.advisories[0].feasible);
        assert!(
            expiry_8a8b
                .signed_duration_since(first_sample.observed_at)
                .num_hours()
                >= 48
        );

        prior.record(
            &first_snapshot,
            first_sample.governed_workers,
            first.desired_workers,
        );
        let first_generation = first_banked
            .credit_deadlines
            .first()
            .map(|_| first_sample.resets_at)
            .unwrap();
        prior.record_credit_alerts(
            first_generation,
            first_banked.credit_deadlines.iter().map(|deadline| {
                (
                    deadline.credit_id.clone(),
                    deadline.severity.map_or(0, AdvisorySeverity::rank),
                )
            }),
        );
        let repeated = evaluate(
            "codex",
            &config,
            &first_snapshot,
            &prior,
            first_sample.governed_workers,
            first_sample.observed_at,
        )
        .unwrap();
        assert!(repeated.banked_resets.unwrap().advisories.is_empty());
        for sample in &replay.samples[(first_poll + 1)..reset_poll] {
            prior.record(
                &snapshot(sample, None),
                sample.governed_workers,
                sample.governed_workers,
            );
        }

        let reset_sample = &replay.samples[reset_poll];
        let future_expiry_one = "2026-10-22T20:35:00Z".parse::<DateTime<Utc>>().unwrap();
        let future_expiry_two = "2026-10-29T18:53:00Z".parse::<DateTime<Utc>>().unwrap();
        let reset_snapshot = snapshot(
            reset_sample,
            Some(ResetCreditsSnapshot {
                available_count: 2,
                credits: Some(vec![
                    ResetCredit {
                        id: "credit-oct-22".into(),
                        reset_type: Some("weekly".into()),
                        status: "available".into(),
                        granted_at: None,
                        expires_at: Some(future_expiry_one),
                        title: None,
                        description: None,
                    },
                    ResetCredit {
                        id: "credit-oct-29".into(),
                        reset_type: Some("weekly".into()),
                        status: "available".into(),
                        granted_at: None,
                        expires_at: Some(future_expiry_two),
                        title: None,
                        description: None,
                    },
                ]),
            }),
        );
        let rebased = evaluate(
            "codex",
            &config,
            &reset_snapshot,
            &prior,
            reset_sample.governed_workers,
            reset_sample.observed_at,
        )
        .unwrap();
        let reset_banked = rebased.banked_resets.unwrap();
        assert_ne!(first_generation, reset_sample.resets_at);
        assert_eq!(reset_banked.credit_deadlines[0].need, 0.99);
        assert_eq!(reset_banked.credit_deadlines[1].need, 1.99);
        let expected_slack = future_expiry_one
            .signed_duration_since(reset_sample.observed_at)
            .num_milliseconds() as f64
            / 3_600_000.0
            - 6.0
            - 0.99 / reset_banked.aggregate_burn_per_hour.unwrap();
        assert!(
            (reset_banked.credit_deadlines[0].slack_hours.unwrap() - expected_slack).abs() < 1e-9
        );
    }

    #[test]
    fn recommends_redemption_at_the_configured_threshold() {
        let now = Utc::now();
        let mut config = account();
        config.banked_resets.enabled = true;
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "codex.secondary".into(),
                used_fraction: 1.0,
                resets_at: now + Duration::days(6),
                duration_minutes: Some(10_080),
                reached: true,
            }],
            eligible_backlog_capacity: None,
            reset_credits: Some(ResetCreditsSnapshot {
                available_count: 1,
                credits: None,
            }),
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };

        let decision =
            evaluate("test", &config, &snapshot, &AccountState::default(), 3, now).unwrap();
        let banked = decision.banked_resets.unwrap();
        assert!(banked.manual_redemption_recommended);
        assert!(banked.freed_quota_usable);
        assert_eq!(decision.desired_workers, 0);
    }

    #[test]
    fn redemption_advice_waits_for_a_usable_freed_quota() {
        let now = Utc::now();
        let mut config = account();
        config.banked_resets.enabled = true;
        let mut snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "codex.secondary".into(),
                used_fraction: 1.0,
                resets_at: now + Duration::days(6),
                duration_minutes: Some(10_080),
                reached: true,
            }],
            eligible_backlog_capacity: Some(0),
            reset_credits: Some(ResetCreditsSnapshot {
                available_count: 1,
                credits: None,
            }),
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };

        let gated = evaluate("test", &config, &snapshot, &AccountState::default(), 3, now).unwrap();
        let banked = gated.banked_resets.unwrap();
        assert!(!banked.manual_redemption_recommended);
        assert!(!banked.freed_quota_usable);
        assert_eq!(banked.reason, "weekly_window_awaiting_usable_freed_quota");
        assert_eq!(banked.desired_workers, config.fleet.min_workers);
        assert_eq!(gated.windows[0].reason, "target_reached");
        assert_eq!(gated.desired_workers, 0);

        // The gate re-evaluates every cycle: eligible demand arriving in the
        // same exhausted generation re-arms the redemption advice through the
        // generation latch, even from a usage reading back below threshold.
        snapshot.eligible_backlog_capacity = Some(3);
        let mut prior = AccountState::default();
        let mut observed_at = now;
        for poll in 0..3 {
            observed_at = now + Duration::minutes(5 * (poll + 1));
            snapshot.observed_at = observed_at;
            prior.record(&snapshot, 3, gated.desired_workers);
        }
        snapshot.windows[0].used_fraction = 0.5;
        snapshot.windows[0].reached = false;
        snapshot.observed_at = observed_at + Duration::minutes(5);
        let re_armed =
            evaluate("test", &config, &snapshot, &prior, 3, snapshot.observed_at).unwrap();
        let banked = re_armed.banked_resets.unwrap();
        assert!(banked.manual_redemption_recommended);
        assert!(banked.freed_quota_usable);
        assert_eq!(banked.reason, "weekly_window_awaiting_manual_redemption");
        assert_eq!(re_armed.desired_workers, 0);
    }

    #[test]
    fn demand_disappearing_mid_hold_gates_the_redemption_advice() {
        let now = Utc::now();
        let mut config = account();
        config.banked_resets.enabled = true;
        config.fleet.min_workers = 1;
        let mut snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "codex.secondary".into(),
                used_fraction: 1.0,
                resets_at: now + Duration::days(6),
                duration_minutes: Some(10_080),
                reached: true,
            }],
            eligible_backlog_capacity: Some(4),
            reset_credits: Some(ResetCreditsSnapshot {
                available_count: 1,
                credits: None,
            }),
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let advised =
            evaluate("test", &config, &snapshot, &AccountState::default(), 3, now).unwrap();
        let banked = advised.banked_resets.unwrap();
        assert!(banked.manual_redemption_recommended);
        assert_eq!(banked.reason, "weekly_window_awaiting_manual_redemption");

        let mut prior = AccountState::default();
        prior.record(&snapshot, 3, advised.desired_workers);
        snapshot.eligible_backlog_capacity = Some(0);
        snapshot.observed_at = now + Duration::minutes(5);
        let drained =
            evaluate("test", &config, &snapshot, &prior, 3, snapshot.observed_at).unwrap();
        let banked = drained.banked_resets.unwrap();
        assert!(!banked.manual_redemption_recommended);
        assert!(!banked.freed_quota_usable);
        assert_eq!(banked.reason, "weekly_window_awaiting_usable_freed_quota");
        // The exhausted window drains identically to the redemption hold
        // (which the zero-demand bound also caps at zero workers); only the
        // advice and its reason change.
        assert_eq!(banked.desired_workers, config.fleet.min_workers);
        assert_eq!(drained.desired_workers, 0);
    }

    #[test]
    fn measured_interactive_use_keeps_redemption_advice_on_an_empty_backlog() {
        let now = Utc::now();
        let reset = now + Duration::days(6);
        let mut config = account();
        config.banked_resets.enabled = true;
        let mut prior = AccountState::default();
        let baseline = now - Duration::hours(30);
        prior.aggregate_burn_history.insert(
            "codex.secondary".into(),
            VecDeque::from(vec![
                AggregateBurnSample {
                    observed_at: baseline,
                    used_fraction: 0.1,
                    resets_at: reset,
                    governed_workers: 0,
                },
                AggregateBurnSample {
                    observed_at: baseline + Duration::hours(15),
                    used_fraction: 0.35,
                    resets_at: reset,
                    governed_workers: 0,
                },
                AggregateBurnSample {
                    observed_at: now - Duration::hours(1),
                    used_fraction: 0.6,
                    resets_at: reset,
                    governed_workers: 0,
                },
            ]),
        );
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "codex.secondary".into(),
                used_fraction: 1.0,
                resets_at: reset,
                duration_minutes: Some(10_080),
                reached: true,
            }],
            eligible_backlog_capacity: Some(0),
            reset_credits: Some(ResetCreditsSnapshot {
                available_count: 1,
                credits: None,
            }),
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };

        let decision = evaluate("test", &config, &snapshot, &prior, 3, now).unwrap();
        let banked = decision.banked_resets.unwrap();
        let exogenous = banked.exogenous_burn_per_hour.unwrap();
        assert!(exogenous > 0.0);
        assert!(banked.freed_quota_usable);
        assert!(banked.manual_redemption_recommended);
        assert_eq!(banked.reason, "weekly_window_awaiting_manual_redemption");
    }

    #[test]
    fn banked_redemption_drains_until_a_new_reset_generation() {
        let now = Utc::now();
        let reset = now + Duration::days(6);
        let mut config = account();
        config.banked_resets.enabled = true;
        config.banked_resets.redeem_at_utilization = 0.8;
        config.fleet.min_workers = 1;
        config.fleet.max_scale_down_per_cycle = 1;
        let mut snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "codex.secondary".into(),
                used_fraction: 0.79,
                resets_at: reset,
                duration_minutes: Some(10_080),
                reached: false,
            }],
            eligible_backlog_capacity: Some(10),
            reset_credits: Some(ResetCreditsSnapshot {
                available_count: 1,
                credits: None,
            }),
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let mut prior = AccountState::default();

        let before = evaluate("test", &config, &snapshot, &prior, 4, now).unwrap();
        assert!(
            !before
                .banked_resets
                .as_ref()
                .unwrap()
                .manual_redemption_recommended
        );
        assert_eq!(before.desired_workers, 4);

        for (poll, (usage, workers, expected)) in
            [(0.8, 4, 3), (0.83, 3, 2), (0.85, 2, 1), (0.86, 1, 1)]
                .into_iter()
                .enumerate()
        {
            let observed_at = now + Duration::minutes(5 * (poll as i64 + 1));
            snapshot.observed_at = observed_at;
            snapshot.windows[0].used_fraction = usage;
            let decision =
                evaluate("test", &config, &snapshot, &prior, workers, observed_at).unwrap();
            let banked = decision.banked_resets.as_ref().unwrap();
            assert!(banked.manual_redemption_recommended, "usage={usage}");
            assert_eq!(banked.reason, "weekly_window_awaiting_manual_redemption");
            assert_eq!(banked.desired_workers, config.fleet.min_workers);
            assert_eq!(decision.desired_workers, expected, "usage={usage}");
            prior.record(&snapshot, workers, decision.desired_workers);
        }

        // More than the 16 retained history samples pass below the threshold.
        // The high-water mark must keep redemption sticky for this generation.
        for poll in 0..18 {
            let observed_at = now + Duration::minutes(25 + poll);
            snapshot.observed_at = observed_at;
            snapshot.windows[0].used_fraction = 0.5;
            let held = evaluate("test", &config, &snapshot, &prior, 1, observed_at).unwrap();
            assert!(
                held.banked_resets
                    .as_ref()
                    .unwrap()
                    .manual_redemption_recommended,
                "same-generation poll {poll}"
            );
            assert_eq!(held.desired_workers, config.fleet.min_workers);
            prior.record(&snapshot, 1, held.desired_workers);
        }

        let observed_at = now + Duration::minutes(43);
        snapshot.observed_at = observed_at;
        snapshot.windows[0].used_fraction = 0.02;
        snapshot.windows[0].resets_at = reset + Duration::days(7);
        let recovered = evaluate("test", &config, &snapshot, &prior, 1, observed_at).unwrap();
        assert!(
            !recovered
                .banked_resets
                .as_ref()
                .unwrap()
                .manual_redemption_recommended
        );
        assert_eq!(recovered.windows[0].reason, "learning_burn_rate");
        assert_eq!(
            recovered.banked_resets.as_ref().unwrap().reason,
            "learning_banked_reset_24h_burn_rate"
        );
    }

    #[test]
    fn missed_credit_deadline_uses_max_workers_and_serializes() {
        let now = Utc::now();
        let mut config = account();
        config.banked_resets.enabled = true;
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "codex.primary".into(),
                used_fraction: 0.25,
                resets_at: now + Duration::days(6),
                duration_minutes: Some(10_080),
                reached: false,
            }],
            eligible_backlog_capacity: Some(10),
            reset_credits: Some(ResetCreditsSnapshot {
                available_count: 1,
                credits: Some(vec![ResetCredit {
                    id: "credit-1".into(),
                    reset_type: Some("weekly".into()),
                    status: "available".into(),
                    granted_at: None,
                    expires_at: Some(now + Duration::hours(1)),
                    title: None,
                    description: None,
                }]),
            }),
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };

        let decision =
            evaluate("test", &config, &snapshot, &AccountState::default(), 3, now).unwrap();
        let banked = decision.banked_resets.as_ref().unwrap();
        assert!(banked.deadline_missed);
        assert_eq!(banked.desired_workers, config.fleet.max_workers);
        serde_json::to_string(&decision).unwrap();
    }

    // --- §9.2 policy resolution: table-driven target/reserve boundary tests ---
    //
    // Each case pins Strategy::CeilingOnly so the resolved target's
    // reached/not-reached outcome (fleet.max_workers vs fleet.min_workers) is
    // determined purely by policy resolution, independent of burn-rate
    // pacing (§9.4), which is out of scope for this boundary sweep.

    struct PolicyBoundaryCase {
        name: &'static str,
        account_target: Option<f64>,
        account_reserve: Option<f64>,
        window_override: Option<WindowPolicy>,
        used_fraction: f64,
        reached_flag: bool,
        expect_target: f64,
        expect_reason: &'static str,
    }

    #[test]
    fn final_target_raises_the_target_only_near_the_reset() {
        let now = Utc::now();
        let within = Duration::hours(48);
        // (account target, time to reset, used, expected target, expected reason)
        let cases = [
            (
                0.85,
                within + Duration::seconds(1),
                0.90,
                0.85,
                "target_reached",
            ),
            (0.85, within, 0.90, 0.98, "below_ceiling"),
            (0.85, Duration::hours(1), 0.90, 0.98, "below_ceiling"),
            (0.85, Duration::hours(1), 0.98, 0.98, "target_reached"),
            (0.99, Duration::hours(1), 0.98, 0.99, "below_ceiling"),
        ];
        for (account_target, remaining, used_fraction, target, reason) in cases {
            let mut config = account();
            config.utilization.target_utilization = Some(account_target);
            config.utilization.strategy = Strategy::CeilingOnly;
            config.utilization.windows.insert(
                "weekly".into(),
                WindowPolicy {
                    final_target: Some(crate::config::FinalTarget {
                        within_seconds: 172_800,
                        target_utilization: 0.98,
                        catch_up: false,
                        finish_before_seconds: None,
                    }),
                    ..Default::default()
                },
            );
            let snapshot = QuotaSnapshot {
                demand_summary: None,
                observed_at: now,
                fresh: true,
                windows: vec![QuotaWindow {
                    id: "weekly".into(),
                    used_fraction,
                    resets_at: now + remaining,
                    duration_minutes: Some(10_080),
                    reached: false,
                }],
                eligible_backlog_capacity: None,
                reset_credits: None,
                backpressure: None,
                saturation: None,
                lane_starved: None,
            };
            let decision =
                evaluate("test", &config, &snapshot, &AccountState::default(), 2, now).unwrap();
            assert_eq!(
                decision.windows[0].target_utilization, target,
                "{remaining}"
            );
            assert_eq!(decision.windows[0].reason, reason, "{remaining}");
        }
    }

    #[test]
    fn final_target_catch_up_paces_to_the_reserve_then_stops_tapering() {
        let now = Utc::now();
        let reset = now + Duration::hours(12);
        let config = catch_up_account();
        let mut snapshot = snapshot_with_weekly_window(now, reset, 0.94);
        let mut prior = AccountState::default();
        prior.windows.insert(
            "weekly".into(),
            WindowSample {
                observed_at: now - Duration::hours(1),
                resets_at: reset,
                used_fraction: 0.935,
                workers: 4,
            },
        );

        let paced = evaluate("test", &config, &snapshot, &prior, 4, now).unwrap();
        // 3 points over the 6 hours to the reserve, at 0.125 points per worker-hour.
        assert_eq!(paced.windows[0].desired_workers, 4);
        assert_eq!(paced.windows[0].reason, "paced_to_reset");

        prior.windows.get_mut("weekly").unwrap().used_fraction = 0.94;
        let probe = evaluate("test", &config, &snapshot, &prior, 4, now).unwrap();
        assert_eq!(probe.windows[0].reason, "probe_reserve_pace");
        assert!(probe.desired_workers > 4);

        snapshot.windows[0].used_fraction = 0.97;
        let before = reset - Duration::hours(6) - Duration::seconds(1);
        snapshot.observed_at = before;
        let reserve = evaluate("test", &config, &snapshot, &prior, 4, before).unwrap();
        assert_eq!(reserve.windows[0].target_utilization, 0.97);
        assert_eq!(reserve.windows[0].desired_workers, 0);

        for remaining in [Duration::hours(6), Duration::minutes(10)] {
            let now = reset - remaining;
            snapshot.observed_at = now;
            let catch_up = evaluate("test", &config, &snapshot, &prior, 4, now).unwrap();
            assert_eq!(catch_up.windows[0].target_utilization, 1.0);
            assert_eq!(catch_up.windows[0].reason, "final_target_catch_up");
            assert_eq!(
                catch_up.windows[0].desired_workers,
                config.fleet.max_workers
            );
            assert!(catch_up.desired_workers > 4);
        }

        snapshot.eligible_backlog_capacity = Some(2);
        let limited =
            evaluate("test", &config, &snapshot, &prior, 2, snapshot.observed_at).unwrap();
        assert_eq!(limited.desired_workers, 2);
        snapshot.fresh = false;
        let stale = evaluate("test", &config, &snapshot, &prior, 2, snapshot.observed_at).unwrap();
        assert!(stale.stale);
        assert_eq!(stale.desired_workers, 2);

        snapshot.fresh = true;
        snapshot.eligible_backlog_capacity = None;
        snapshot.windows[0].used_fraction = 1.0;
        let reached =
            evaluate("test", &config, &snapshot, &prior, 2, snapshot.observed_at).unwrap();
        assert_eq!(reached.windows[0].reason, "target_reached");
        assert_eq!(reached.windows[0].desired_workers, 0);

        snapshot.windows[0].used_fraction = 0.97;
        let due = evaluate("test", &config, &snapshot, &prior, 2, reset).unwrap();
        assert_eq!(due.windows[0].reason, "reset_due");
    }

    #[test]
    fn final_target_catch_up_preserves_reserve_with_banked_credits_and_short_limit() {
        let now = Utc::now();
        let reset = now + Duration::hours(7);
        let mut config = catch_up_account();
        config.banked_resets.enabled = true;
        config.banked_resets.full_speed = true;
        let mut snapshot = snapshot_with_weekly_window(now, reset, 0.97);
        snapshot.eligible_backlog_capacity = Some(config.fleet.max_workers);
        snapshot.reset_credits = Some(ResetCreditsSnapshot {
            available_count: 1,
            credits: None,
        });
        let prior = AccountState::default();

        let reserved = evaluate("test", &config, &snapshot, &prior, 0, now).unwrap();
        assert_eq!(reserved.windows[0].target_utilization, 0.97);
        assert_eq!(reserved.desired_workers, 0);
        assert!(
            !reserved
                .banked_resets
                .unwrap()
                .manual_redemption_recommended
        );

        let now = now + Duration::hours(1);
        snapshot.observed_at = now;
        let catch_up = evaluate("test", &config, &snapshot, &prior, 0, now).unwrap();
        assert!(catch_up.desired_workers > 0);

        snapshot.windows.push(QuotaWindow {
            id: "five_hour".into(),
            used_fraction: 1.0,
            resets_at: now + Duration::hours(1),
            duration_minutes: Some(300),
            reached: true,
        });
        let capped = evaluate("test", &config, &snapshot, &prior, 0, now).unwrap();
        assert_eq!(capped.binding_window.as_deref(), Some("five_hour"));
        assert_eq!(capped.desired_workers, 0);
    }

    #[test]
    fn codex_catch_up_follows_the_weekly_duration() {
        let config: Config =
            serde_yaml::from_str(include_str!("../deploy/codinghome/codex.yaml")).unwrap();
        let now = Utc::now();
        let reset = now + Duration::hours(2);
        let mut snapshot = snapshot_with_weekly_window(now, reset, 0.97);
        snapshot.windows[0].id = "codex.secondary".into();
        snapshot.windows.push(QuotaWindow {
            id: "codex.primary".into(),
            used_fraction: 0.95,
            resets_at: now + Duration::hours(1),
            duration_minutes: Some(300),
            reached: false,
        });
        let decision = evaluate(
            "codex",
            &config.accounts["codex"],
            &snapshot,
            &AccountState::default(),
            0,
            now,
        )
        .unwrap();
        assert_eq!(decision.windows[0].reason, "final_target_catch_up");
        assert_eq!(decision.windows[0].target_utilization, 1.0);
        assert_eq!(decision.windows[1].reason, "target_reached");
        assert_eq!(decision.windows[1].target_utilization, 0.95);
        assert_eq!(decision.desired_workers, 0);
    }

    #[test]
    fn finish_deadline_accelerates_as_the_one_hour_buffer_approaches() {
        let reset = Utc::now() + Duration::hours(6);
        let mut config = catch_up_account();
        config
            .utilization
            .windows
            .get_mut("weekly")
            .unwrap()
            .final_target
            .as_mut()
            .unwrap()
            .finish_before_seconds = Some(3600);
        config.banked_resets.enabled = true;
        config.banked_resets.full_speed = true;
        config.fleet.max_scale_up_per_cycle = 2;

        for (hours_left, expected_workers, expected_reason) in [
            (6, 1, "paced_to_finish_deadline"),
            (4, 3, "paced_to_finish_deadline"),
            (2, 9, "paced_to_finish_deadline"),
            (1, 10, "final_target_catch_up"),
        ] {
            let now = reset - Duration::hours(hours_left);
            let mut snapshot = snapshot_with_weekly_window(now, reset, 0.98);
            snapshot.reset_credits = Some(ResetCreditsSnapshot {
                available_count: 1,
                credits: None,
            });
            snapshot.eligible_backlog_capacity = Some(7);
            let mut prior = AccountState::default();
            prior.windows.insert(
                "weekly".into(),
                WindowSample {
                    observed_at: now - Duration::hours(1),
                    resets_at: reset,
                    used_fraction: 0.964,
                    workers: 4,
                },
            );

            let result = evaluate("test", &config, &snapshot, &prior, 4, now).unwrap();
            assert_eq!(result.windows[0].reason, expected_reason);
            assert_eq!(result.windows[0].desired_workers, expected_workers);
            assert_eq!(result.desired_workers, expected_workers.min(6));
            let limits = result.catch_up_limits.unwrap();
            assert_eq!(limits.requested_workers, expected_workers);
            assert_eq!(limits.at_fleet_ceiling, expected_workers == 10);
            assert_eq!(limits.demand_limited, expected_workers > 7);
            assert_eq!(limits.scale_up_step_limited, expected_workers > 6);
        }
    }

    fn catch_up_account() -> AccountConfig {
        let mut config = account();
        config.utilization.windows.insert(
            "weekly".into(),
            WindowPolicy {
                target_utilization: Some(0.97),
                final_target: Some(FinalTarget {
                    within_seconds: 21_600,
                    target_utilization: 1.0,
                    catch_up: true,
                    finish_before_seconds: None,
                }),
                ..Default::default()
            },
        );
        config
    }

    fn snapshot_with_weekly_window(
        observed_at: DateTime<Utc>,
        resets_at: DateTime<Utc>,
        used_fraction: f64,
    ) -> QuotaSnapshot {
        QuotaSnapshot {
            observed_at,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction,
                resets_at,
                duration_minutes: Some(10_080),
                reached: false,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
            demand_summary: None,
        }
    }

    #[test]
    fn policy_resolution_boundary_values() {
        let now = Utc::now();
        let resets_at = now + Duration::hours(4);
        let cases = [
            PolicyBoundaryCase {
                name: "target at maximum edge (1.0) reached exactly at full utilization",
                account_target: Some(1.0),
                account_reserve: None,
                window_override: None,
                used_fraction: 1.0,
                reached_flag: false,
                expect_target: 1.0,
                expect_reason: "target_reached",
            },
            PolicyBoundaryCase {
                name: "target at maximum edge (1.0) not reached just below full utilization",
                account_target: Some(1.0),
                account_reserve: None,
                window_override: None,
                used_fraction: 0.999_999_999,
                reached_flag: false,
                expect_target: 1.0,
                expect_reason: "below_ceiling",
            },
            PolicyBoundaryCase {
                name: "near-zero target not reached at zero utilization",
                account_target: Some(0.000_1),
                account_reserve: None,
                window_override: None,
                used_fraction: 0.0,
                reached_flag: false,
                expect_target: 0.000_1,
                expect_reason: "below_ceiling",
            },
            PolicyBoundaryCase {
                name: "zero utilization stays below a maximal target",
                account_target: Some(1.0),
                account_reserve: None,
                window_override: None,
                used_fraction: 0.0,
                reached_flag: false,
                expect_target: 1.0,
                expect_reason: "below_ceiling",
            },
            PolicyBoundaryCase {
                name: "reserve_fraction at minimum edge (0.0) converts to target 1.0 and reaches at full utilization",
                account_target: None,
                account_reserve: Some(0.0),
                window_override: None,
                used_fraction: 1.0,
                reached_flag: false,
                expect_target: 1.0,
                expect_reason: "target_reached",
            },
            PolicyBoundaryCase {
                name: "reserve_fraction at minimum edge (0.0) does not reach just below full utilization",
                account_target: None,
                account_reserve: Some(0.0),
                window_override: None,
                used_fraction: 0.999_999_999,
                reached_flag: false,
                expect_target: 1.0,
                expect_reason: "below_ceiling",
            },
            PolicyBoundaryCase {
                name: "window override target_utilization wins over the account default target",
                account_target: Some(0.5),
                account_reserve: None,
                window_override: Some(WindowPolicy {
                    target_utilization: Some(1.0),
                    ..Default::default()
                }),
                used_fraction: 1.0,
                reached_flag: false,
                expect_target: 1.0,
                expect_reason: "target_reached",
            },
            PolicyBoundaryCase {
                name: "window override reserve_fraction at minimum edge wins over the account default target",
                account_target: Some(0.5),
                account_reserve: None,
                window_override: Some(WindowPolicy {
                    reserve_fraction: Some(0.0),
                    ..Default::default()
                }),
                used_fraction: 1.0,
                reached_flag: false,
                expect_target: 1.0,
                expect_reason: "target_reached",
            },
            PolicyBoundaryCase {
                name: "window override with enabled=true and no target falls back to the account default",
                account_target: Some(0.9),
                account_reserve: None,
                window_override: Some(WindowPolicy {
                    enabled: Some(true),
                    ..Default::default()
                }),
                used_fraction: 0.9,
                reached_flag: false,
                expect_target: 0.9,
                expect_reason: "target_reached",
            },
            PolicyBoundaryCase {
                name: "provider-reported reached flag wins even far below the resolved target",
                account_target: Some(0.9),
                account_reserve: None,
                window_override: None,
                used_fraction: 0.1,
                reached_flag: true,
                expect_target: 0.9,
                expect_reason: "target_reached",
            },
        ];

        for case in cases {
            let mut windows = BTreeMap::new();
            if let Some(policy) = case.window_override {
                windows.insert("weekly".to_string(), policy);
            }
            let mut config = account();
            config.utilization.target_utilization = case.account_target;
            config.utilization.reserve_fraction = case.account_reserve;
            config.utilization.strategy = Strategy::CeilingOnly;
            config.utilization.windows = windows;

            let snapshot = QuotaSnapshot {
                demand_summary: None,
                observed_at: now,
                fresh: true,
                windows: vec![QuotaWindow {
                    id: "weekly".into(),
                    used_fraction: case.used_fraction,
                    resets_at,
                    duration_minutes: Some(10_080),
                    reached: case.reached_flag,
                }],
                eligible_backlog_capacity: None,
                reset_credits: None,
                backpressure: None,
                saturation: None,
                lane_starved: None,
            };

            let decision = evaluate("test", &config, &snapshot, &AccountState::default(), 2, now)
                .unwrap_or_else(|err| panic!("case {:?}: evaluate failed: {err}", case.name));
            assert_eq!(
                decision.windows[0].target_utilization, case.expect_target,
                "case {:?}: resolved target mismatch",
                case.name
            );
            assert_eq!(
                decision.windows[0].reason, case.expect_reason,
                "case {:?}: reason mismatch",
                case.name
            );
            let expected_window_workers = if case.expect_reason == "target_reached" {
                config.fleet.min_workers
            } else {
                config.fleet.max_workers
            };
            assert_eq!(
                decision.windows[0].desired_workers, expected_window_workers,
                "case {:?}: per-window desired_workers mismatch",
                case.name
            );
        }
    }

    #[test]
    fn disabled_window_is_skipped_while_other_windows_are_still_evaluated() {
        let now = Utc::now();
        let mut windows = BTreeMap::new();
        windows.insert(
            "disabled_window".to_string(),
            WindowPolicy {
                enabled: Some(false),
                ..Default::default()
            },
        );
        let mut config = account();
        config.utilization.windows = windows;

        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![
                QuotaWindow {
                    id: "disabled_window".into(),
                    used_fraction: 1.0,
                    resets_at: now + Duration::hours(1),
                    duration_minutes: Some(300),
                    reached: true,
                },
                QuotaWindow {
                    id: "weekly".into(),
                    used_fraction: 0.1,
                    resets_at: now + Duration::days(1),
                    duration_minutes: Some(10_080),
                    reached: false,
                },
            ],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };

        let decision =
            evaluate("test", &config, &snapshot, &AccountState::default(), 2, now).unwrap();
        assert_eq!(decision.windows.len(), 1);
        assert_eq!(decision.windows[0].id, "weekly");
    }

    #[test]
    fn all_windows_disabled_fails_evaluation() {
        let now = Utc::now();
        let mut windows = BTreeMap::new();
        windows.insert(
            "weekly".to_string(),
            WindowPolicy {
                enabled: Some(false),
                ..Default::default()
            },
        );
        let mut config = account();
        config.utilization.windows = windows;

        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                used_fraction: 0.5,
                resets_at: now + Duration::days(1),
                duration_minutes: Some(10_080),
                reached: false,
            }],
            eligible_backlog_capacity: None,
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };

        let error =
            evaluate("test", &config, &snapshot, &AccountState::default(), 2, now).unwrap_err();
        assert!(error.to_string().contains("no enabled quota windows"));
    }

    fn decision_for_backpressure(
        current_workers: u32,
        desired_workers: u32,
        stale: bool,
    ) -> Decision {
        Decision {
            account: "test".to_owned(),
            observed_at: Utc::now(),
            current_workers,
            desired_workers,
            stale,
            windows: Vec::new(),
            binding_window: None,
            banked_resets: None,
            backpressure: None,
            saturation: None,
            unowned_workers: 0,
            desired_total: None,
            catch_up_limits: None,
        }
    }

    fn backpressure_snapshot(
        observed_at: DateTime<Utc>,
        fresh: bool,
        fraction: Option<f64>,
    ) -> QuotaSnapshot {
        QuotaSnapshot {
            demand_summary: None,
            observed_at,
            fresh,
            windows: Vec::new(),
            eligible_backlog_capacity: None,
            reset_credits: None,
            saturation: None,
            lane_starved: None,
            backpressure: Some(crate::model::BackpressureSnapshot {
                upstream_429_fraction: fraction,
                attempts: fraction.map_or(0, |_| 30),
                window_seconds: 300,
            }),
        }
    }

    #[test]
    fn backpressure_transitions_and_quiet_recovery_follow_the_configured_cycles() {
        let now = Utc::now();
        let policy = BackpressureConfig::default();
        let mut state = BackpressureState::default();
        let mut decision = decision_for_backpressure(5, 8, false);
        state = apply_backpressure(
            &mut decision,
            &policy,
            &state,
            &backpressure_snapshot(now, true, Some(0.3)),
            1,
            now,
        );
        assert_eq!(state.mode, BackpressureMode::Hold);
        assert_eq!(decision.desired_workers, 5);
        assert!(decision.backpressure.as_ref().unwrap().brake_changed);

        let mut decision = decision_for_backpressure(5, 8, false);
        state = apply_backpressure(
            &mut decision,
            &policy,
            &state,
            &backpressure_snapshot(now + Duration::seconds(1), true, Some(0.6)),
            1,
            now + Duration::seconds(1),
        );
        assert_eq!(state.mode, BackpressureMode::StepDown);
        assert_eq!(decision.desired_workers, 4);

        for quiet_cycle in 1..=policy.quiet_cycles {
            let at = now + Duration::seconds(quiet_cycle as i64 + 1);
            let mut decision = decision_for_backpressure(5, 8, false);
            state = apply_backpressure(
                &mut decision,
                &policy,
                &state,
                &backpressure_snapshot(at, true, Some(0.05)),
                1,
                at,
            );
            assert_eq!(
                state.mode,
                if quiet_cycle < policy.quiet_cycles {
                    BackpressureMode::StepDown
                } else {
                    BackpressureMode::Hold
                }
            );
        }
        for quiet_cycle in 0..policy.quiet_cycles {
            let at = now + Duration::seconds(policy.quiet_cycles as i64 + quiet_cycle as i64 + 2);
            let mut decision = decision_for_backpressure(5, 8, false);
            state = apply_backpressure(
                &mut decision,
                &policy,
                &state,
                &backpressure_snapshot(at, true, Some(0.05)),
                1,
                at,
            );
        }
        assert_eq!(state.mode, BackpressureMode::Normal);
    }

    #[test]
    fn absent_insufficient_or_stale_backpressure_signal_does_not_advance_state() {
        let now = Utc::now();
        let policy = BackpressureConfig::default();
        let prior = BackpressureState {
            mode: BackpressureMode::Hold,
            quiet_cycles: 1,
            last_usable_sample_at: Some(now),
        };
        for snapshot in [
            QuotaSnapshot {
                demand_summary: None,
                backpressure: None,
                saturation: None,
                ..backpressure_snapshot(now + Duration::seconds(30), true, None)
            },
            backpressure_snapshot(now + Duration::seconds(30), true, None),
        ] {
            let mut decision = decision_for_backpressure(5, 8, false);
            let updated = apply_backpressure(
                &mut decision,
                &policy,
                &prior,
                &snapshot,
                1,
                now + Duration::seconds(30),
            );
            assert_eq!(updated.mode, BackpressureMode::Hold);
            assert_eq!(updated.quiet_cycles, 1);
            assert_eq!(decision.backpressure.as_ref().unwrap().fraction, None);
        }

        let mut stale_decision = decision_for_backpressure(5, 8, true);
        let updated = apply_backpressure(
            &mut stale_decision,
            &policy,
            &prior,
            &backpressure_snapshot(now + Duration::seconds(30), true, Some(0.9)),
            1,
            now + Duration::seconds(30),
        );
        assert_eq!(updated.mode, BackpressureMode::Hold);
        assert_eq!(updated.quiet_cycles, 1);
        assert_eq!(
            stale_decision.backpressure.as_ref().unwrap().fraction,
            Some(0.9)
        );
    }

    #[test]
    fn backpressure_caps_elastic_workers_without_changing_the_unowned_roster_floor() {
        let now = Utc::now();
        let policy = BackpressureConfig::default();
        let prior = BackpressureState::default();
        let mut decision = decision_for_backpressure(5, 8, false);
        decision.unowned_workers = 3;
        decision.desired_total = Some(11);
        let updated = apply_backpressure(
            &mut decision,
            &policy,
            &prior,
            &backpressure_snapshot(now, true, Some(0.3)),
            1,
            now,
        );

        assert_eq!(updated.mode, BackpressureMode::Hold);
        assert_eq!(decision.current_workers, 5);
        assert_eq!(decision.desired_workers, 5);
        assert_eq!(decision.unowned_workers, 3);
        assert_eq!(decision.desired_total, Some(8));
    }

    #[test]
    fn serialized_decision_exposes_backpressure_fields_only_when_policy_runs() {
        let now = Utc::now();
        let mut decision = decision_for_backpressure(5, 8, false);
        let _ = apply_backpressure(
            &mut decision,
            &BackpressureConfig::default(),
            &BackpressureState::default(),
            &backpressure_snapshot(now, true, Some(0.3)),
            1,
            now,
        );
        let event_decision = serde_json::to_value(&decision).unwrap();
        assert_eq!(event_decision["backpressure"]["state"], "hold");
        assert_eq!(event_decision["backpressure"]["fraction"], 0.3);
        assert_eq!(event_decision["backpressure"]["brake_changed"], true);

        let without_policy = serde_json::to_value(decision_for_backpressure(5, 8, false)).unwrap();
        assert!(without_policy.get("backpressure").is_none());
    }

    mod backpressure_proptests {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn brake_is_monotone_and_never_crosses_the_worker_floor(
                min_workers in 0u32..10,
                current_extra in 0u32..20,
                desired_extra in 0u32..20,
                step_down in any::<bool>(),
            ) {
                let now = Utc::now();
                let current_workers = min_workers + current_extra;
                let original_desired = min_workers + desired_extra;
                let mode = if step_down { BackpressureMode::StepDown } else { BackpressureMode::Hold };
                let prior = BackpressureState {
                    mode,
                    quiet_cycles: 0,
                    last_usable_sample_at: Some(now),
                };
                let snapshot = backpressure_snapshot(now, true, Some(0.25));
                let mut decision = decision_for_backpressure(current_workers, original_desired, false);
                let _ = apply_backpressure(
                    &mut decision,
                    &BackpressureConfig::default(),
                    &prior,
                    &snapshot,
                    min_workers,
                    now,
                );

                prop_assert!(decision.desired_workers <= original_desired);
                prop_assert!(decision.desired_workers >= min_workers);
                prop_assert_eq!(
                    decision.backpressure.as_ref().unwrap().brake_changed,
                    decision.desired_workers < original_desired,
                );
            }

            #[test]
            fn a_no_signal_run_releases_by_the_configured_timeout(
                release_seconds in 1u64..300,
                elapsed_seconds in 0u64..600,
            ) {
                let now = Utc::now();
                let policy = BackpressureConfig {
                    signal_loss_release_seconds: release_seconds,
                    ..BackpressureConfig::default()
                };
                let prior = BackpressureState {
                    mode: BackpressureMode::StepDown,
                    quiet_cycles: 2,
                    last_usable_sample_at: Some(now),
                };
                let snapshot = backpressure_snapshot(now + Duration::seconds(elapsed_seconds as i64), true, None);
                let mut decision = decision_for_backpressure(5, 4, false);
                let updated = apply_backpressure(
                    &mut decision,
                    &policy,
                    &prior,
                    &snapshot,
                    1,
                    now + Duration::seconds(elapsed_seconds as i64),
                );

                if elapsed_seconds >= release_seconds {
                    prop_assert_eq!(updated.mode, BackpressureMode::Normal);
                    prop_assert!(decision.backpressure.as_ref().unwrap().released_on_signal_loss);
                } else {
                    prop_assert_eq!(updated.mode, BackpressureMode::StepDown);
                    prop_assert!(!decision.backpressure.as_ref().unwrap().released_on_signal_loss);
                }
            }
        }
    }

    // --- §17.2 property tests: clamping and monotonic safety ---

    mod proptests {
        use super::*;
        use proptest::prelude::*;

        prop_compose! {
            fn arb_fleet()(
                min_workers in 0u32..6,
                extra_for_max in 0u32..10,
                bootstrap_extra in 0u32..6,
                max_scale_up_per_cycle in 0u32..6,
                max_scale_down_per_cycle in 0u32..6,
            ) -> FleetConfig {
                let max_workers = min_workers + extra_for_max;
                FleetConfig {
                    min_workers,
                    max_workers,
                    bootstrap_workers: bootstrap_extra.min(max_workers),
                    max_scale_up_per_cycle,
                    max_scale_down_per_cycle,
                    observer: Some(WorkerObserverConfig::Static { workers: 0 }),
                    actuator: ActuatorConfig::None,
                    observer_reconciliation: ObserverReconciliation::default(),
                    hosts: None,
                    takeover: Vec::new(),
                    takeover_helper: None,
                }
            }
        }

        prop_compose! {
            fn arb_account()(
                fleet in arb_fleet(),
                target in 0.01f64..=1.0,
                ceiling_only in any::<bool>(),
                stale_after_seconds in 1u64..3600,
                minimum_sample_seconds in 1u64..600,
            ) -> AccountConfig {
                AccountConfig {
                    source: SourceConfig::NormalizedFile { path: "x".into() },
                    fleet,
                    utilization: UtilizationConfig {
                        target_utilization: Some(target),
                        reserve_fraction: None,
                        strategy: if ceiling_only {
                            crate::config::Strategy::CeilingOnly
                        } else {
                            crate::config::Strategy::LinearToReset
                        },
                        stale_after_seconds,
                        stale_behavior: StaleBehavior::Hold,
                        minimum_sample_seconds,
                        backpressure: None,
                        zai_saturation: None,
                        windows: BTreeMap::new(),
                    },
                    banked_resets: BankedResetConfig::default(),
                }
            }
        }

        fn single_window_snapshot(
            now: DateTime<Utc>,
            id: &str,
            used_fraction: f64,
            resets_in_hours: i64,
            reached: bool,
        ) -> QuotaSnapshot {
            QuotaSnapshot {
                demand_summary: None,
                observed_at: now,
                fresh: true,
                windows: vec![QuotaWindow {
                    id: id.into(),
                    used_fraction,
                    resets_at: now + Duration::hours(resets_in_hours),
                    duration_minutes: Some(300),
                    reached,
                }],
                eligible_backlog_capacity: None,
                reset_credits: None,
                backpressure: None,
                saturation: None,
                lane_starved: None,
            }
        }

        proptest! {
            /// §17.2: "desired count is always within fleet bounds."
            #[test]
            fn desired_workers_always_within_fleet_bounds(
                config in arb_account(),
                used_fraction in 0.0f64..=1.0,
                current_workers in 0u32..20,
                reached in any::<bool>(),
                resets_in_hours in 1i64..200,
            ) {
                let now = Utc::now();
                let snapshot = single_window_snapshot(now, "weekly", used_fraction, resets_in_hours, reached);
                let decision = evaluate(
                    "prop",
                    &config,
                    &snapshot,
                    &AccountState::default(),
                    current_workers,
                    now,
                )
                .unwrap();
                prop_assert!(decision.desired_workers >= config.fleet.min_workers);
                prop_assert!(decision.desired_workers <= config.fleet.max_workers);
                for window in &decision.windows {
                    prop_assert!(window.desired_workers >= config.fleet.min_workers);
                    prop_assert!(window.desired_workers <= config.fleet.max_workers);
                }
            }

            /// §23.4 / WP16: the elastic result never exceeds `max_workers`,
            /// never goes negative, and a floor at or above the pool target
            /// yields `min_workers` -- for any owned/unowned mix and any usage.
            #[test]
            fn elastic_decision_respects_the_elastic_ceiling_and_the_floor(
                config in arb_account(),
                owned in 0u32..20,
                unowned in 1u32..20,
                used_fraction in 0.0f64..=1.0,
            ) {
                // Owned workers must already lie inside the elastic range, as
                // `fleet::current_workers` enforces before evaluation.
                let owned = owned.min(config.fleet.max_workers).max(config.fleet.min_workers);
                let now = Utc::now();
                let snapshot = QuotaSnapshot {
            demand_summary: None,
                    observed_at: now,
                    fresh: true,
                    windows: vec![QuotaWindow {
                        id: "weekly".into(),
                        used_fraction,
                        resets_at: now + Duration::hours(4),
                        duration_minutes: Some(10_080),
                        reached: false,
                    }],
                    eligible_backlog_capacity: None,
                    reset_credits: None,
                    backpressure: None,
                    saturation: None,
                    lane_starved: None,
                };
                let decision = evaluate_pool(
                    "prop",
                    &config,
                    &snapshot,
                    &AccountState::default(),
                    owned,
                    unowned,
                    now,
                )
                .unwrap();
                prop_assert!(decision.desired_workers <= config.fleet.max_workers);
                prop_assert!(decision.desired_workers >= config.fleet.min_workers);
                prop_assert_eq!(decision.unowned_workers, unowned);
                prop_assert_eq!(
                    decision.desired_total,
                    Some(decision.desired_workers + unowned)
                );
            }

            /// §9.1 / §17.2: "stale decisions never exceed current workers" -- true for
            /// both StaleBehavior variants, regardless of how the fleet's min_workers
            /// floor relates to the currently observed worker count.
            #[test]
            fn stale_decision_never_exceeds_current_workers(
                mut config in arb_account(),
                current_workers in 0u32..20,
                stale_via_fresh_flag in any::<bool>(),
                extra_staleness_seconds in 0u64..10_000,
                use_min_workers_behavior in any::<bool>(),
                used_fraction in 0.0f64..=1.0,
            ) {
                config.utilization.stale_behavior = if use_min_workers_behavior {
                    StaleBehavior::MinWorkers
                } else {
                    StaleBehavior::Hold
                };
                let now = Utc::now();
                let observed_at = if stale_via_fresh_flag {
                    now
                } else {
                    now - Duration::seconds(
                        (config.utilization.stale_after_seconds + extra_staleness_seconds + 1) as i64,
                    )
                };
                let snapshot = QuotaSnapshot {
            demand_summary: None,
                    observed_at,
                    fresh: !stale_via_fresh_flag,
                    windows: vec![QuotaWindow {
                        id: "weekly".into(),
                        used_fraction,
                        resets_at: now + Duration::hours(4),
                        duration_minutes: Some(10_080),
                        reached: false,
                    }],
                    eligible_backlog_capacity: None,
                    reset_credits: None,
                    backpressure: None,
                    saturation: None,
                    lane_starved: None,
                };
                let decision = evaluate(
                    "prop",
                    &config,
                    &snapshot,
                    &AccountState::default(),
                    current_workers,
                    now,
                )
                .unwrap();
                prop_assert!(decision.stale);
                prop_assert!(decision.desired_workers <= current_workers);
            }

            /// §17.2: "adding another enabled window cannot increase the raw account
            /// target." Compares the same account/current_workers against a snapshot
            /// with one window vs. the same snapshot plus a second enabled window;
            /// apply_step_limits is monotonic non-decreasing in its raw input for a
            /// fixed (current_workers, config), so this holds at the emitted
            /// desired_workers level too. banked_resets stays disabled (the default)
            /// so it cannot confound which window is binding.
            #[test]
            fn adding_an_enabled_window_never_raises_the_desired_workers(
                config in arb_account(),
                current_workers in 0u32..20,
                used_fraction_a in 0.0f64..=1.0,
                reached_a in any::<bool>(),
                resets_in_hours_a in 1i64..200,
                used_fraction_b in 0.0f64..=1.0,
                reached_b in any::<bool>(),
                resets_in_hours_b in 1i64..200,
            ) {
                prop_assert!(!config.banked_resets.enabled);
                let now = Utc::now();
                let window_a = QuotaWindow {
                    id: "w0".into(),
                    used_fraction: used_fraction_a,
                    resets_at: now + Duration::hours(resets_in_hours_a),
                    duration_minutes: Some(300),
                    reached: reached_a,
                };
                let window_b = QuotaWindow {
                    id: "w1".into(),
                    used_fraction: used_fraction_b,
                    resets_at: now + Duration::hours(resets_in_hours_b),
                    duration_minutes: Some(300),
                    reached: reached_b,
                };
                let snapshot_one = QuotaSnapshot {
            demand_summary: None,
                    observed_at: now,
                    fresh: true,
                    windows: vec![window_a.clone()],
                    eligible_backlog_capacity: None,
                    reset_credits: None,
                    backpressure: None,
                    saturation: None,
                    lane_starved: None,
                };
                let snapshot_two = QuotaSnapshot {
            demand_summary: None,
                    observed_at: now,
                    fresh: true,
                    windows: vec![window_a, window_b],
                    eligible_backlog_capacity: None,
                    reset_credits: None,
                    backpressure: None,
                    saturation: None,
                    lane_starved: None,
                };
                let decision_one = evaluate(
                    "prop",
                    &config,
                    &snapshot_one,
                    &AccountState::default(),
                    current_workers,
                    now,
                )
                .unwrap();
                let decision_two = evaluate(
                    "prop",
                    &config,
                    &snapshot_two,
                    &AccountState::default(),
                    current_workers,
                    now,
                )
                .unwrap();
                prop_assert!(decision_two.desired_workers <= decision_one.desired_workers);
            }
        }
    }

    // --- §17.5/§9.8: controller trace simulations (bursty, idle, reset-heavy) ---
    //
    // Unlike the single- and two-cycle unit tests above, these replay a full
    // week-long synthetic trace through `evaluate`, closing the feedback loop
    // the way `main::run_cycle` does: each cycle's `desired_workers` becomes
    // the next cycle's `current_workers`, and a non-stale snapshot is folded
    // into `AccountState` via `record` before the next cycle runs.
    mod trace_simulations {
        use super::*;
        use crate::testsupport::clock::FakeClock;

        /// Evaluates one simulated cycle exactly like `main::run_cycle`: computes
        /// the decision, and -- for a non-stale cycle only, matching production
        /// (a stale cycle updates only `last_target`, never `record`) -- folds
        /// the observed snapshot into `prior` using the just-decided
        /// `desired_workers` as the sample's worker count. The trace always
        /// simulates successful actuation, so this mirrors production's
        /// `actuated == true` path.
        fn step(
            config: &AccountConfig,
            prior: &mut AccountState,
            workers: u32,
            snapshot: &QuotaSnapshot,
            now: DateTime<Utc>,
        ) -> Decision {
            let decision = evaluate("trace", config, snapshot, prior, workers, now).unwrap();
            if !decision.stale {
                prior.record(snapshot, decision.desired_workers, decision.desired_workers);
            }
            decision
        }

        fn trace_account(target: f64, max_workers: u32, step_limit: u32) -> AccountConfig {
            let mut config = account();
            config.utilization.strategy = Strategy::LinearToReset;
            config.utilization.target_utilization = Some(target);
            config.fleet.max_workers = max_workers;
            config.fleet.max_scale_up_per_cycle = step_limit;
            config.fleet.max_scale_down_per_cycle = step_limit;
            config
        }

        /// §17.5: "oscillation remains bounded" -- re-asserted directly on every
        /// simulated cycle as a regression net, on top of the structural
        /// guarantee `apply_step_limits` already provides.
        fn assert_bounded_step(previous: u32, decision: &Decision, config: &AccountConfig) {
            let delta = i64::from(decision.desired_workers) - i64::from(previous);
            assert!(
                delta <= i64::from(config.fleet.max_scale_up_per_cycle),
                "scale-up step {delta} exceeded max_scale_up_per_cycle {}",
                config.fleet.max_scale_up_per_cycle
            );
            assert!(
                -delta <= i64::from(config.fleet.max_scale_down_per_cycle),
                "scale-down step {delta} exceeded max_scale_down_per_cycle {}",
                config.fleet.max_scale_down_per_cycle
            );
            assert!(decision.desired_workers >= config.fleet.min_workers);
            assert!(decision.desired_workers <= config.fleet.max_workers);
        }

        fn hours(value: f64) -> Duration {
            Duration::milliseconds((value * 3_600_000.0) as i64)
        }

        /// §17.5 idle scenario / §9.8: a genuinely silent account -- zero
        /// consumption for a full week, replayed as 40 cycles. Every cycle
        /// after the first observes an exact-zero delta, which
        /// `estimate_burn_per_worker` must treat as censored (consistent with
        /// any true delta in `[0, one_quantization_step)`, never confirmed
        /// zero consumption -- see its doc comment), not as a learned rate of
        /// zero that would otherwise leave the fleet stuck. The controller
        /// must settle at `bootstrap_workers` once and hold there for the
        /// entire trace: never scaling up further (nothing to pace to) and
        /// never scaling back down to `min_workers` on the mere absence of a
        /// usable rate.
        #[test]
        fn idle_trace_holds_at_bootstrap_workers_without_runaway_scale_up() {
            let clock = FakeClock::default();
            let config = trace_account(0.9, 20, 5);
            let resets_at = clock.now() + Duration::days(7);
            let cycle_hours = 24.0 * 7.0 / 40.0;

            let mut prior = AccountState::default();
            let mut workers = 0u32;
            for cycle in 0..40u32 {
                clock.advance(hours(cycle_hours));
                let snapshot = QuotaSnapshot {
                    demand_summary: None,
                    observed_at: clock.now(),
                    fresh: true,
                    windows: vec![QuotaWindow {
                        id: "weekly".into(),
                        used_fraction: 0.0,
                        resets_at,
                        duration_minutes: Some(10_080),
                        reached: false,
                    }],
                    eligible_backlog_capacity: None,
                    reset_credits: None,
                    backpressure: None,
                    saturation: None,
                    lane_starved: None,
                };
                let decision = step(&config, &mut prior, workers, &snapshot, clock.now());
                assert_bounded_step(workers, &decision, &config);
                assert_eq!(
                    decision.desired_workers, config.fleet.bootstrap_workers,
                    "cycle {cycle}: a genuinely idle account must settle at bootstrap_workers \
                     and never scale up or down from there"
                );
                workers = decision.desired_workers;
            }
        }

        /// §17.5 bursty scenario / §9.8: irregular consumption spikes against
        /// an otherwise silent baseline, plus one stale gap mid-trace.
        /// `used_fraction` is monotonic non-decreasing within the one
        /// generation this trace covers, so once a burst pushes it past the
        /// target, `target_reached` is structurally permanent for every
        /// remaining cycle -- the burst itself can overshoot the target (the
        /// v0.1 two-point estimator cannot see a burst coming; §9.8 lists
        /// exactly this as future estimator hardening), but the controller
        /// must never oscillate back up afterward, and the injected stale gap
        /// must never scale workers up regardless of where it lands.
        #[test]
        fn bursty_trace_settles_at_target_reached_and_never_scales_up_through_a_stale_gap() {
            let clock = FakeClock::default();
            let config = trace_account(0.9, 5, 3);
            let target = config.utilization.target_utilization.unwrap();
            let resets_at = clock.now() + Duration::days(7);
            let cycle_hours = 24.0 * 7.0 / 40.0;
            let stale_cycle = 6usize;

            let mut prior = AccountState::default();
            let mut workers = 0u32;
            let mut used_fraction = 0.0f64;
            let mut trace = Vec::new();
            for cycle in 0..40usize {
                clock.advance(hours(cycle_hours));
                let stale = cycle == stale_cycle;
                if !stale {
                    // A burst every fifth cycle; silent otherwise.
                    let rate = if cycle % 5 == 4 { 0.08 } else { 0.0 };
                    used_fraction = (used_fraction + workers as f64 * rate * cycle_hours).min(1.0);
                }
                let snapshot = QuotaSnapshot {
                    demand_summary: None,
                    observed_at: clock.now(),
                    fresh: !stale,
                    windows: vec![QuotaWindow {
                        id: "weekly".into(),
                        used_fraction,
                        resets_at,
                        duration_minutes: Some(10_080),
                        reached: used_fraction >= 1.0,
                    }],
                    eligible_backlog_capacity: None,
                    reset_credits: None,
                    backpressure: None,
                    saturation: None,
                    lane_starved: None,
                };
                let decision = step(&config, &mut prior, workers, &snapshot, clock.now());
                assert_bounded_step(workers, &decision, &config);
                assert!(used_fraction <= 1.0 + 1e-9);
                if stale {
                    assert!(decision.stale);
                    assert!(
                        decision.desired_workers <= workers,
                        "cycle {cycle}: a stale interval must never scale up"
                    );
                }
                trace.push((decision.clone(), used_fraction));
                workers = decision.desired_workers;
            }

            let crossing = trace
                .iter()
                .position(|(_, observed)| *observed >= target)
                .unwrap_or_else(|| {
                    panic!("bursty trace should cross the target at least once: {trace:#?}")
                });
            for (decision, observed) in &trace[crossing..] {
                assert!(*observed >= target - 1e-9);
                assert_eq!(decision.desired_workers, config.fleet.min_workers);
                if !decision.stale {
                    assert_eq!(decision.windows[0].reason, "target_reached");
                }
            }
        }

        /// §17.5 reset-heavy scenario / §9.3/§9.8: a short window resetting
        /// every 5 hours across a week-long trace (33 generations, 4 cycles
        /// each). `max_workers` is chosen low enough that even a full
        /// generation spent entirely at the ceiling cannot reach the target
        /// (`4 workers * 0.03/hr * 5h = 0.6 < 0.8`), so utilization never
        /// exceeding the target is a safety-scenario property, not a
        /// coincidence of tuning. Each generation must restart learning from
        /// scratch -- no sample from a prior generation may be extrapolated
        /// across the boundary (§9.3) -- and a reset the clock has reached
        /// but the provider has not yet published must hold rather than
        /// guess.
        #[test]
        fn reset_heavy_trace_restarts_learning_each_generation_and_holds_at_the_boundary() {
            let clock = FakeClock::default();
            let config = trace_account(0.8, 4, 3);
            let target = config.utilization.target_utilization.unwrap();
            let generation_hours = 5.0;
            let cycles_per_generation = 4;
            let cycle_gap_hours = generation_hours / f64::from(cycles_per_generation);
            let per_worker_rate = 0.03;

            let mut prior = AccountState::default();
            let mut workers = 0u32;

            for generation in 0..33u32 {
                let resets_at = clock.now() + hours(generation_hours);
                let mut used_fraction = 0.0f64;
                for cycle in 0..cycles_per_generation {
                    clock.advance(hours(cycle_gap_hours));
                    used_fraction = (used_fraction
                        + workers as f64 * per_worker_rate * cycle_gap_hours)
                        .min(1.0);
                    let snapshot = QuotaSnapshot {
                        demand_summary: None,
                        observed_at: clock.now(),
                        fresh: true,
                        windows: vec![QuotaWindow {
                            id: "five_hour".into(),
                            used_fraction,
                            resets_at,
                            duration_minutes: Some(300),
                            reached: used_fraction >= 1.0,
                        }],
                        eligible_backlog_capacity: None,
                        reset_credits: None,
                        backpressure: None,
                        saturation: None,
                        lane_starved: None,
                    };
                    let decision = step(&config, &mut prior, workers, &snapshot, clock.now());
                    assert_bounded_step(workers, &decision, &config);
                    assert!(
                        used_fraction <= target + 1e-9,
                        "generation {generation} cycle {cycle}: utilization {used_fraction} \
                         exceeded target {target}"
                    );
                    if generation > 0 && cycle == 0 {
                        assert_ne!(
                            decision.windows[0].reason, "paced_to_reset",
                            "generation {generation}: the first cycle of a new generation must \
                             not extrapolate the prior generation's rate across the boundary"
                        );
                    }
                    workers = decision.desired_workers;
                }

                // The clock has reached this generation's boundary, but the
                // "provider" has not yet published a new one -- §9.3 requires
                // holding, not extrapolating.
                clock.set(resets_at + Duration::seconds(1));
                let pending_rollover = QuotaSnapshot {
                    demand_summary: None,
                    observed_at: clock.now(),
                    fresh: true,
                    windows: vec![QuotaWindow {
                        id: "five_hour".into(),
                        used_fraction,
                        resets_at,
                        duration_minutes: Some(300),
                        reached: used_fraction >= 1.0,
                    }],
                    eligible_backlog_capacity: None,
                    reset_credits: None,
                    backpressure: None,
                    saturation: None,
                    lane_starved: None,
                };
                let decision = step(&config, &mut prior, workers, &pending_rollover, clock.now());
                assert_eq!(
                    decision.windows[0].reason, "reset_due",
                    "generation {generation}: a reset the clock has passed but the provider has \
                     not published must hold"
                );
                assert_eq!(
                    decision.desired_workers, workers,
                    "generation {generation}: reset_due must hold at the current worker count, \
                     not extrapolate"
                );
                workers = decision.desired_workers;
            }
        }
    }

    /// subgov-a5c14e89: eligible backlog capacity is a hard bound on desired
    /// workers for every provider and strategy, so no quota window -- however
    /// permissive -- can outvote measured demand (plan §26.4: spare quota
    /// alone never launches a worker).
    #[test]
    fn eligible_backlog_capacity_binds_desired_across_binding_windows() {
        let now = Utc::now();
        let mut cfg = account();
        cfg.fleet.max_workers = 10;
        cfg.fleet.max_scale_down_per_cycle = 10;
        cfg.utilization.target_utilization = Some(0.9);
        cfg.utilization.windows.insert(
            "five_hour".into(),
            WindowPolicy {
                strategy: Some(Strategy::CeilingOnly),
                ..Default::default()
            },
        );
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "five_hour".into(),
                used_fraction: 0.1,
                resets_at: now + Duration::hours(3),
                reached: false,
                duration_minutes: Some(300),
            }],
            eligible_backlog_capacity: Some(4),
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        // Below the target, CeilingOnly alone would ask for max_workers;
        // with no published capacity the controller reads demand as
        // unbounded and grows straight to it -- exactly the legacy Z.AI
        // command-source defect (desired pinned at max_workers).
        let unbounded = QuotaSnapshot {
            eligible_backlog_capacity: None,
            ..snapshot.clone()
        };
        assert_eq!(
            evaluate("acct", &cfg, &unbounded, &AccountState::default(), 2, now)
                .unwrap()
                .desired_workers,
            10,
            "a snapshot without eligible_backlog_capacity is unbounded demand"
        );
        assert_eq!(
            evaluate("acct", &cfg, &snapshot, &AccountState::default(), 8, now)
                .unwrap()
                .desired_workers,
            4,
            "measured demand must bound the quota window's max_workers ask"
        );
        // A smaller current fleet can only grow within measured demand.
        assert_eq!(
            evaluate("acct", &cfg, &snapshot, &AccountState::default(), 1, now)
                .unwrap()
                .desired_workers,
            4,
            "growth stops at the measured bound, not at fleet max_workers"
        );
    }

    /// subgov-a5c14e89: converging down to measured demand steps gradually
    /// (idle-only, at most max_scale_down_per_cycle) and never overshoots
    /// below the demand bound.
    #[test]
    fn backlog_capacity_down_steps_converge_gradually_to_demand() {
        let now = Utc::now();
        let mut cfg = account();
        cfg.fleet.max_workers = 18;
        cfg.fleet.max_scale_up_per_cycle = 1;
        cfg.fleet.max_scale_down_per_cycle = 1;
        cfg.utilization.target_utilization = Some(0.9);
        cfg.utilization.windows.insert(
            "five_hour".into(),
            WindowPolicy {
                strategy: Some(Strategy::CeilingOnly),
                ..Default::default()
            },
        );
        let snapshot = QuotaSnapshot {
            demand_summary: None,
            observed_at: now,
            fresh: true,
            windows: vec![QuotaWindow {
                id: "five_hour".into(),
                used_fraction: 0.1,
                resets_at: now + Duration::hours(3),
                reached: false,
                duration_minutes: Some(300),
            }],
            eligible_backlog_capacity: Some(10),
            reset_credits: None,
            backpressure: None,
            saturation: None,
            lane_starved: None,
        };
        let mut current = 18;
        for expected in (10..=17).rev() {
            let decision = evaluate(
                "acct",
                &cfg,
                &snapshot,
                &AccountState::default(),
                current,
                now,
            )
            .unwrap();
            assert_eq!(
                decision.desired_workers, expected,
                "each cycle steps down exactly one worker toward measured demand"
            );
            current = decision.desired_workers;
        }
        let converged =
            evaluate("acct", &cfg, &snapshot, &AccountState::default(), 10, now).unwrap();
        assert_eq!(
            converged.desired_workers, 10,
            "convergence holds at the measured bound"
        );
    }
}
