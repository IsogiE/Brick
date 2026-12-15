//! Sparse checks planned from the viewer's authenticated Warcraft Logs catalogue.
use super::*;
use crate::warcraftlogs::{by_pull, Review};

const LIVE_INTERVAL_MS: i64 = 2 * 60 * 60 * 1000;
const MAX_SAMPLES: usize = 64;
const MAX_FAILED_SAMPLES: usize = 3;
/// A settled model is worked out again after this long even when nothing it
/// reads is known to have changed.
const SETTLED_MS: i64 = 1_000;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Snapshot {
    pub tickets: Vec<Ticket>,
    pub planned: Option<Key>,
}
pub(crate) struct Plan {
    pub next: Option<Pull>,
    pub pending: Option<Ticket>,
    pub alignments: Vec<Alignment>,
}
#[cfg(test)]
thread_local! {
    /// How many times this thread has worked out a plan.
    pub(crate) static PLANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
/// A model the sampler has nothing left to change: applying `samples` to
/// `review` left the review exactly as it was. `apply_to` and `plan` read only
/// these two, the account epoch, the guild generation and the clock, and they
/// read the clock only to ask whether an expiry or a pull's end has passed.
/// So until one of those changes, or the next such time arrives, running them
/// again gives the same answer and the viewer can skip it while painting.
pub(crate) struct Settled {
    review: Review,
    samples: Snapshot,
    generation: u64,
    /// The epoch `apply_to` ran with.
    epoch: u64,
    from_ms: i64,
    until_ms: i64,
    /// The key the plan wants next, with the epoch it was planned for.
    wanted: Option<(u64, Option<Key>)>,
}
impl Settled {
    fn holds(&self, samples: &Snapshot, review: &Review, now: i64) -> bool {
        self.from_ms <= now
            && now < self.until_ms
            && self.generation == guild::request_generation()
            && self.samples == *samples
            && self.review.same_state(review)
    }
}
/// The first time at or after `from` at which the clock alone can change what
/// `apply_to` or `plan` decide: a ticket, a clock or a derived proof expires,
/// or a pull of a growing recording ends.
fn next_deadline(samples: &Snapshot, review: &Review, from: i64) -> i64 {
    let tickets = samples.tickets.iter().map(|ticket| ticket.job.expires_at);
    let clocks = review.content_timing.values().flat_map(|alignment| {
        [
            Some(alignment.expires_at),
            alignment
                .derived
                .as_ref()
                .map(|derived| derived.proof.expires_at),
        ]
        .into_iter()
        .flatten()
    });
    let pulls = review.pull_candidates().map(|pull| pull.end_ms);
    tickets
        .chain(clocks)
        .chain(pulls)
        .filter(|at| *at >= from)
        .min()
        .unwrap_or(i64::MAX)
        .min(from.saturating_add(SETTLED_MS))
}
fn same_pull(key: &Key, pull: &Pull) -> bool {
    key.report == pull.report
        && key.pull_id == pull.id
        && key.start_ms == pull.start_ms
        && key.end_ms == pull.end_ms
}
fn current_ticket(ticket: &Ticket, review: &Review, cap: &Capability, epoch: u64) -> bool {
    ticket.key.auth_epoch == epoch
        && ticket.key.guild_generation == guild::request_generation()
        && review
            .pull_candidates()
            .any(|pull| ticket.key.matches(&review.replay, pull, cap))
        && ticket
            .job
            .validate(&ticket.key, &ticket.guild_id, &ticket.member_hash, None)
            .is_ok()
}
fn agrees(left: &Alignment, right: &Alignment) -> bool {
    let expected =
        left.result.video_seconds + (right.key.start_ms - left.key.start_ms) as f64 / 1000.0;
    (expected - right.result.video_seconds).abs()
        <= (left.result.uncertainty_seconds + right.result.uncertainty_seconds).max(1.0)
}
fn random_later<'a>(review: &Review, options: impl Iterator<Item = &'a Pull>) -> Option<&'a Pull> {
    options.min_by_key(|p| {
        let mut hash = Sha256::new();
        hash.update(format!(
            "{:?}:{}:{}:{}:{}",
            review.replay.provider,
            review.replay.video_id,
            review.replay.broadcast_id,
            p.report,
            p.id
        ));
        <[u8; 32]>::from(hash.finalize())
    })
}
/// Spread retries across observed lineups and raid time without guessing which
/// character owns a recording. Missing attendance can never exclude a pull.
fn diverse_retry<'a>(
    options: impl Iterator<Item = &'a Pull>,
    attempted: &[&Pull],
) -> Option<&'a Pull> {
    use std::{cmp::Reverse, collections::BTreeSet};
    let known = attempted.iter().any(|pull| pull.friendly_players.is_some());
    let seen: BTreeSet<_> = attempted
        .iter()
        .filter_map(|pull| pull.friendly_players.as_ref())
        .flatten()
        .copied()
        .collect();
    let encounters: BTreeSet<_> = attempted.iter().map(|pull| pull.encounter).collect();
    options.min_by_key(|pull| {
        let newcomers = if known {
            pull.friendly_players
                .iter()
                .flatten()
                .filter(|id| !seen.contains(*id))
                .count()
        } else {
            0
        };
        let gap = attempted
            .iter()
            .map(|old| pull.start_ms.abs_diff(old.start_ms))
            .min()
            .unwrap_or(0);
        (
            Reverse(newcomers),
            Reverse(!encounters.contains(&pull.encounter)),
            Reverse(gap),
            pull.start_ms,
            pull.report.as_str(),
            pull.id,
        )
    })
}

impl Snapshot {
    pub fn remember(&mut self, ticket: Ticket) {
        self.tickets.retain(|old| {
            !old.expired()
                && old.key.same_recording(&ticket.key)
                && !(old.key.report == ticket.key.report && old.key.pull_id == ticket.key.pull_id)
        });
        if self.tickets.len() >= MAX_SAMPLES {
            return;
        }
        if self
            .planned
            .as_ref()
            .is_some_and(|key| key.report == ticket.key.report && key.pull_id == ticket.key.pull_id)
            && !ticket.pending()
        {
            self.planned = None;
        }
        self.tickets.push(ticket);
    }
    /// Called only after the encrypted vault's guild, Discord account and WCL
    /// session checks. Persisted process epochs are not reusable credentials.
    pub fn rebound(&self, review: &Review, epoch: u64, access: &guild::Access) -> Self {
        let Some(cap) = review.content_capability.as_ref() else {
            return Self::default();
        };
        let rebind = |key: &Key| {
            let pull = review.pull_candidates().find(|pull| same_pull(key, pull))?;
            let mut old = key.clone();
            old.guild_generation = guild::request_generation();
            old.auth_epoch = epoch;
            old.matches(&review.replay, pull, cap).then_some(old)
        };
        let member = member_hash(access);
        let tickets = self
            .tickets
            .iter()
            .take(MAX_SAMPLES)
            .filter_map(|ticket| {
                if ticket.guild_id != access.guild_id || ticket.member_hash != member {
                    return None;
                }
                let mut ticket = ticket.clone();
                ticket.key = rebind(&ticket.key)?;
                ticket
                    .job
                    .validate(&ticket.key, &access.guild_id, &member, None)
                    .ok()?;
                Some(ticket)
            })
            .collect();
        Self {
            tickets,
            planned: self.planned.as_ref().and_then(rebind),
        }
    }
    /// `apply_to`, skipped while `settled` shows it would change nothing.
    pub fn settle(&self, settled: &mut Option<Settled>, review: &mut Review, epoch: u64) {
        let now = now_ms();
        if settled
            .as_ref()
            .is_some_and(|settled| settled.epoch == epoch && settled.holds(self, review, now))
        {
            return;
        }
        *settled = None;
        let generation = guild::request_generation();
        let before = review.clone();
        self.apply_to(review, epoch);
        // Only a run that changed nothing, under one guild generation and a
        // clock that did not step back, says what the next run would do.
        if before.same_state(review) && guild::request_generation() == generation && now_ms() >= now
        {
            *settled = Some(Settled {
                until_ms: next_deadline(self, &before, now),
                review: before,
                samples: self.clone(),
                generation,
                epoch,
                from_ms: now,
                wanted: None,
            });
        }
    }

    /// The key `plan` wants measured next: its pending ticket, else its next
    /// pull. Planned once for a settled model, and again when that ends.
    pub fn wanted<'a>(
        &self,
        settled: &'a mut Option<Settled>,
        review: &Review,
        epoch: u64,
    ) -> std::borrow::Cow<'a, Option<Key>> {
        use std::borrow::Cow;
        let now = now_ms();
        if !settled
            .as_ref()
            .is_some_and(|settled| settled.holds(self, review, now))
        {
            *settled = None;
        }
        let Some(settled) = settled.as_mut() else {
            return Cow::Owned(self.wanted_now(review, epoch));
        };
        let wanted = match settled.wanted.take() {
            Some((planned, key)) if planned == epoch => key,
            _ => {
                let key = self.wanted_now(review, epoch);
                let after = now_ms();
                if after < now
                    || after >= settled.until_ms
                    || guild::request_generation() != settled.generation
                {
                    return Cow::Owned(key);
                }
                key
            }
        };
        let (_, wanted) = settled.wanted.insert((epoch, wanted));
        Cow::Borrowed(wanted)
    }

    fn wanted_now(&self, review: &Review, epoch: u64) -> Option<Key> {
        let cap = review.content_capability.as_ref()?;
        let plan = self.plan(review, epoch);
        plan.pending.map(|ticket| ticket.key).or_else(|| {
            plan.next
                .map(|pull| Key::new(&review.replay, &pull, cap, epoch))
        })
    }

    /// Keep server clocks independent of this viewer's sparse sample tickets.
    /// A fresh conflicting measurement or confirmed missing range still takes precedence.
    pub fn apply_to(&self, review: &mut Review, epoch: u64) {
        let tickets: Vec<_> = self
            .tickets
            .iter()
            .filter(|ticket| {
                review
                    .content_capability
                    .as_ref()
                    .is_some_and(|cap| current_ticket(ticket, review, cap, epoch))
            })
            .collect();
        let measured: Vec<_> = tickets
            .iter()
            .filter_map(|ticket| ticket.alignment())
            .collect();
        let replay = &review.replay;
        let pulls: std::collections::HashMap<_, _> = review
            .pulls
            .iter()
            .chain(&review.alternative_pulls)
            .map(|pull| ((pull.report.as_str(), pull.id), pull))
            .collect();
        let cap = review.content_capability.as_ref();
        review.content_timing.retain(|_, shared| {
            shared.recording_timing()
                && shared.key.auth_epoch == epoch
                && cap.is_some_and(|cap| {
                    pulls
                        .get(&(shared.key.report.as_str(), shared.key.pull_id))
                        .is_some_and(|pull| shared.matches(replay, pull, cap))
                })
                && !measured.iter().any(|point| {
                    point.key.same_recording_report(&shared.key)
                        && ((shared.result.video_seconds
                            + (point.key.start_ms - shared.key.start_ms) as f64 / 1000.0)
                            - point.result.video_seconds)
                            .abs()
                            > (shared.result.uncertainty_seconds + point.result.uncertainty_seconds)
                                .max(0.1)
                })
                && !tickets.iter().any(|ticket| {
                    !ticket.expired()
                        && ticket.key.same_recording_report(&shared.key)
                        && ticket.job.status == Status::Failed
                        && ticket
                            .job
                            .validate(&ticket.key, &ticket.guild_id, &ticket.member_hash, None)
                            .is_ok()
                        && ticket.job.error.as_deref() == Some("missing_footage")
                        && ticket.key.start_ms < shared.key.end_ms
                        && ticket.key.end_ms > shared.key.start_ms
                })
        });
        let invalid: Vec<_> = review
            .content_timing
            .iter()
            .filter(|(_, alignment)| alignment.derived.is_some())
            .filter(|(_, alignment)| {
                !review.pull_candidates().any(|pull| {
                    pull.report == alignment.key.report
                        && pull.id == alignment.key.pull_id
                        && review.content_alignment(pull).is_some()
                })
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in invalid {
            review.content_timing.remove(&key);
        }
        // Exact current measurements supersede local derivations immediately.
        // Agreeing direct server clocks retain their report-wide provenance.
        for alignment in measured {
            if by_pull(
                &review.content_timing,
                &alignment.key.report,
                alignment.key.pull_id,
            )
            .is_none_or(|old| old.derived.is_some())
            {
                review.content_timing.insert(
                    (alignment.key.report.clone(), alignment.key.pull_id),
                    alignment,
                );
            }
        }
        review.prefer_verified_pulls();
        // Plan from the post-revocation model, so a completed target ticket is
        // usable in this update even when its previous derived clock was ready.
        for alignment in self.plan(review, epoch).alignments {
            if by_pull(
                &review.content_timing,
                &alignment.key.report,
                alignment.key.pull_id,
            )
            .is_none()
            {
                review.content_timing.insert(
                    (alignment.key.report.clone(), alignment.key.pull_id),
                    alignment,
                );
            }
        }
        review.prefer_verified_pulls();
    }

    pub fn plan(&self, review: &Review, epoch: u64) -> Plan {
        #[cfg(test)]
        PLANS.with(|plans| plans.set(plans.get() + 1));
        let mut plan = Plan {
            next: None,
            pending: None,
            alignments: vec![],
        };
        let Some(cap) = review.content_capability.as_ref() else {
            return plan;
        };
        if review.candidate_count() > 4096 || self.tickets.len() > MAX_SAMPLES {
            return plan;
        }
        let now = now_ms();
        let mut visible: Vec<_> = review
            .pulls
            .iter()
            .filter(|p| p.end_ms > p.start_ms && (!review.replay.growing || p.end_ms <= now))
            .collect();
        visible.sort_by_key(|p| (p.start_ms, p.report.as_str(), p.id));
        let visible_keys: std::collections::BTreeSet<_> = visible
            .iter()
            .map(|pull| (pull.report.as_str(), pull.id))
            .collect();
        let mut pulls = visible.clone();
        if !review.replay.growing {
            // A hidden logger can supply a different sample for its own report.
            // Keep live drift checks on their existing displayed-pull schedule.
            pulls.extend(
                review
                    .alternative_pulls
                    .iter()
                    .filter(|p| p.end_ms > p.start_ms),
            );
            pulls.sort_by_key(|p| (p.start_ms, p.report.as_str(), p.id));
        }
        let tickets: Vec<_> = self
            .tickets
            .iter()
            .filter(|ticket| current_ticket(ticket, review, cap, epoch))
            .collect();
        let ticket_for = |pull: &Pull| {
            tickets
                .iter()
                .find(|ticket| same_pull(&ticket.key, pull))
                .copied()
        };
        let precise = |pull: &Pull| {
            review.content_alignment(pull).is_some_and(|alignment| {
                alignment.key.auth_epoch == epoch
                    && (alignment.recording_timing()
                        || ticket_for(pull)
                            .and_then(Ticket::alignment)
                            .is_some_and(|exact| {
                                exact.key == alignment.key && exact.version() == alignment.version()
                            }))
            })
        };
        // Failed searches are not evidence of an offset. Bound automatic
        // fallback per report; a growing stream may try a fresh two-hour window.
        let can_sample = |pull: &Pull| {
            if !review.replay.growing && precise(pull) {
                return false;
            }
            tickets
                .iter()
                .filter(|t| {
                    t.key.report == pull.report
                        && matches!(t.job.status, Status::Failed | Status::Canceled)
                        && (!review.replay.growing
                            || t.key.start_ms > pull.start_ms.saturating_sub(LIVE_INTERVAL_MS))
                })
                .count()
                < MAX_FAILED_SAMPLES
        };
        plan.pending = tickets
            .iter()
            .find(|ticket| ticket.pending())
            .map(|t| (*t).clone());
        // Displayed gaps determine which archive reports need a clock. Once a
        // report needs one, all its original candidates can supply the sample;
        // already-covered or entirely hidden reports create no extra work.
        // Different logger clocks still retain their own keys and failure limits.
        let mut reports = Vec::new();
        for pull in &visible {
            if (review.replay.growing || !precise(pull)) && !reports.contains(&pull.report.as_str())
            {
                reports.push(pull.report.as_str());
            }
        }
        for &report in &reports {
            let group: Vec<_> = pulls
                .iter()
                .copied()
                .filter(|p| p.report == report)
                .collect();
            // Exact measurements and reusable clocks can jointly cover an
            // archive. Do not submit a sample for already precise footage.
            if !review.replay.growing && group.iter().all(|pull| precise(pull)) {
                continue;
            }
            let usable: Vec<_> = group
                .iter()
                .copied()
                .filter(|p| {
                    ticket_for(p).map_or_else(
                        || can_sample(p),
                        |t| !matches!(t.job.status, Status::Failed | Status::Canceled),
                    )
                })
                .collect();
            let attempted: Vec<_> = group
                .iter()
                .copied()
                .filter(|pull| ticket_for(pull).is_some())
                .collect();
            let retry = attempted.iter().any(|pull| {
                ticket_for(pull).is_some_and(|ticket| {
                    matches!(ticket.job.status, Status::Failed | Status::Canceled)
                })
            });
            let first = if retry {
                // A successful diversified retry is now the anchor; do not go
                // back and scan every earlier pull while its shared clock loads.
                usable
                    .iter()
                    .copied()
                    .find(|pull| ticket_for(pull).and_then(Ticket::alignment).is_some())
                    .or_else(|| diverse_retry(usable.iter().copied(), &attempted))
            } else {
                usable.first().copied()
            };
            let Some(first) = first else {
                continue;
            };
            // Already-covered hidden duplicates must not move the later-check
            // midpoint past a displayed gap. Keep the displayed extent and all
            // actual attempts, plus useful unverified hidden candidates.
            let last = group
                .iter()
                .rev()
                .copied()
                .find(|pull| {
                    visible_keys.contains(&(pull.report.as_str(), pull.id))
                        || ticket_for(pull).is_some()
                        || !precise(pull)
                })
                .unwrap_or(first);
            let mut points: Vec<_> = group
                .iter()
                .filter_map(|p| ticket_for(p).and_then(Ticket::alignment))
                .collect();
            points.sort_by_key(|p| (p.key.start_ms, p.key.pull_id));
            let halfway = first.start_ms + (last.start_ms - first.start_ms) / 2;
            let later = |p: &Pull| p.start_ms >= halfway && p.start_ms >= first.end_ms;
            let checked_later = usable
                .iter()
                .any(|p| later(p) && ticket_for(p).and_then(Ticket::alignment).is_some());
            let mut next = if ticket_for(first).and_then(Ticket::alignment).is_none() {
                Some(first)
            } else {
                None
            };
            if next.is_none() {
                if review.replay.growing {
                    let due = points
                        .last()
                        .unwrap()
                        .key
                        .start_ms
                        .saturating_add(LIVE_INTERVAL_MS);
                    next = usable
                        .iter()
                        .copied()
                        .find(|p| p.start_ms >= due && ticket_for(p).is_none());
                } else if !checked_later {
                    let options = usable
                        .iter()
                        .copied()
                        .filter(|p| later(p) && ticket_for(p).is_none());
                    next = if retry {
                        diverse_retry(options, &attempted)
                    } else {
                        random_later(review, options)
                    };
                }
            }
            // Conflicting checks leave a gap. Additional checks narrow that gap,
            // rather than averaging a discontinuity into every subsequent pull.
            for pair in points.windows(2) {
                let (left, right) = (&pair[0], &pair[1]);
                if agrees(left, right) {
                    continue;
                }
                let middle = left.key.start_ms + (right.key.start_ms - left.key.start_ms) / 2;
                if let Some(extra) = usable
                    .iter()
                    .copied()
                    .filter(|p| {
                        p.start_ms > left.key.start_ms
                            && p.start_ms < right.key.start_ms
                            && ticket_for(p).is_none()
                    })
                    .min_by_key(|p| (p.start_ms - middle).abs())
                {
                    next = Some(extra);
                    break;
                }
            }
            if next.is_none() && !review.replay.growing && points.len() >= 2 {
                let (left, right) = (&points[points.len() - 2], points.last().unwrap());
                if left.key.end_ms > right.key.start_ms || !agrees(left, right) {
                    next = random_later(
                        review,
                        usable
                            .iter()
                            .copied()
                            .filter(|p| p.start_ms >= right.key.end_ms && ticket_for(p).is_none()),
                    );
                }
            }
            let missing: Vec<_> = tickets
                .iter()
                .filter(|t| {
                    t.key.report == report
                        && t.job.status == Status::Failed
                        && matches!(t.job.error.as_deref(), Some("missing_footage"))
                })
                .map(|t| (t.key.start_ms, t.key.end_ms))
                .collect();
            if next.is_none() {
                // An unverified pull is a gap, not evidence that every
                // subsequent pull before the later check is also absent.
                for &(_, end) in &missing {
                    if let Some(after) = usable.iter().copied().find(|p| p.start_ms >= end) {
                        if ticket_for(after).is_none() {
                            next = Some(after);
                            break;
                        }
                    }
                }
            }
            if plan.next.is_none() {
                plan.next = next.cloned();
            }
            // The sampler retains exact viewer measurements. Report-wide
            // timing comes from independently validated recording timing.
            for pull in &group {
                if let Some(exact) = ticket_for(pull).and_then(Ticket::alignment) {
                    plan.alignments.push(exact);
                }
            }
        }
        // Per-pull clocks carry the server's read policy: a pull it flags is
        // the next sample, and a report it has not placed at all gets its
        // first read. Nothing else is sampled once the server places pulls.
        let policy = review
            .content_timing
            .values()
            .any(|alignment| alignment.needs_read.is_some());
        let flagged = |pull: &Pull| {
            review.content_alignment(pull).map_or_else(
                || {
                    !review
                        .content_timing
                        .values()
                        .any(|a| a.key.report == pull.report && a.needs_read.is_some())
                },
                |alignment| alignment.needs_read == Some(true) && alignment.key.auth_epoch == epoch,
            )
        };
        if policy {
            let budget = |pull: &Pull| {
                tickets
                    .iter()
                    .filter(|t| {
                        t.key.report == pull.report
                            && matches!(t.job.status, Status::Failed | Status::Canceled)
                    })
                    .count()
                    < MAX_FAILED_SAMPLES
            };
            plan.next = visible
                .iter()
                .copied()
                .find(|p| flagged(p) && ticket_for(p).is_none() && budget(p))
                .cloned();
        }
        // Freeze a still-valid choice across refreshes, other viewers' busy work,
        // and restarts. Never evict first samples and then submit them repeatedly.
        if let Some(pull) = self
            .planned
            .as_ref()
            .filter(|key| key.auth_epoch == epoch)
            .and_then(|key| {
                pulls
                    .iter()
                    .find(|p| key.matches(&review.replay, p, cap))
                    .copied()
            })
            .filter(|p| {
                ticket_for(p).is_none()
                    && can_sample(p)
                    && (review.replay.growing || reports.contains(&p.report.as_str()))
                    // An old unsubmitted chronological retry must not override
                    // the better choice learned from a failed sample.
                    && (!tickets.iter().any(|ticket| {
                        ticket.key.report == p.report
                            && matches!(ticket.job.status, Status::Failed | Status::Canceled)
                    }) || plan.next.as_ref().is_some_and(|next| {
                        next.report == p.report && next.id == p.id
                    }))
                    && (review.replay.growing
                        || !review.content_alignment(p).is_some_and(|a| a.recording_timing()))
                    && (!policy || flagged(p))
            })
        {
            plan.next = Some(pull.clone());
        }
        if plan.pending.is_some() || tickets.len() >= MAX_SAMPLES {
            plan.next = None;
        }
        plan
    }
}
pub(crate) fn submit(
    access: &guild::Access,
    key: Key,
    signature: &BossSignature,
    cancel: &AtomicBool,
) -> Result<Ticket, String> {
    super::submit_to(access, key, signature, cancel, &format!("{PATH}/sample"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn review() -> Review {
        let (mut replay, pull, cap, _) = test_ticket();
        replay.available_seconds = 20_000;
        Review {
            complete_reports: Default::default(),
            alternative_pulls: Default::default(),
            replay,
            pulls: (0..12)
                .map(|i| {
                    let mut p = pull.clone();
                    p.id = i + 1;
                    p.start_ms += i as i64 * 600_000;
                    p.end_ms += i as i64 * 600_000;
                    p
                })
                .collect(),

            content_timing: Default::default(),

            pov: Default::default(),
            content_capability: Some(cap),
        }
    }
    fn ticket(review: &Review, pull: &Pull, shift: f64) -> Ticket {
        let (_, _, _, mut ticket) = test_ticket();
        let first = review.pulls.iter().map(|p| p.start_ms).min().unwrap();
        ticket.key = Key::new(
            &review.replay,
            pull,
            review.content_capability.as_ref().unwrap(),
            0,
        );
        let scope = ticket.job.scope.as_mut().unwrap();
        scope.report = pull.report.clone();
        scope.pull_id = pull.id;
        scope.duration_seconds = ticket.key.duration();
        scope.timeline.duration_seconds = review.replay.available_seconds as f64;
        scope.timeline.raw_started_at_ms = review.replay.start_ms().ok();
        let result = ticket.job.result.as_mut().unwrap();
        result.video_seconds = 15.25 + (pull.start_ms - first) as f64 / 1000.0 + shift;
        result.seek_video_seconds = result.video_seconds;
        result.coverage.fight_end_seconds = ticket.key.duration();
        ticket
            .job
            .validate(&ticket.key, &ticket.guild_id, &ticket.member_hash, None)
            .unwrap();
        ticket
    }
    fn measured_ticket(review: &Review, pull: &Pull, seconds: f64) -> Ticket {
        let (_, _, _, mut ticket) = test_ticket();
        ticket.key = Key::new(
            &review.replay,
            pull,
            review.content_capability.as_ref().unwrap(),
            0,
        );
        let scope = ticket.job.scope.as_mut().unwrap();
        scope.report = pull.report.clone();
        scope.pull_id = pull.id;
        scope.duration_seconds = ticket.key.duration();
        scope.timeline.duration_seconds = review.replay.available_seconds as f64;
        let result = ticket.job.result.as_mut().unwrap();
        result.video_seconds = seconds;
        result.seek_video_seconds = seconds;
        result.uncertainty_seconds = 0.1;
        result.coverage.fight_end_seconds = ticket.key.duration();
        ticket
    }

    /// Settles `review` under `saved`, retrying if this thread was stalled
    /// for longer than a settled model is trusted.
    fn settled(saved: &Snapshot, review: &mut Review) -> Settled {
        for _ in 0..20 {
            let mut memo = None;
            saved.settle(&mut memo, review, 0);
            saved.settle(&mut memo, review, 0);
            if let Some(memo) = memo {
                return memo;
            }
        }
        panic!("the sample model never settled");
    }
    #[test]
    fn a_settled_model_skips_the_plan_until_an_input_or_the_clock_changes_it() {
        let mut review = review();
        let mut saved = Snapshot::default();
        saved.remember(ticket(&review, &review.pulls[0].clone(), 0.0));
        let memo = settled(&saved, &mut review);
        assert_eq!(memo.epoch, 0);
        assert!(memo.until_ms > memo.from_ms && memo.until_ms <= memo.from_ms + SETTLED_MS);
        // Only inside its window, and never when the clock stepped back.
        assert!(memo.holds(&saved, &review, memo.from_ms));
        assert!(memo.holds(&saved, &review, memo.until_ms - 1));
        assert!(!memo.holds(&saved, &review, memo.until_ms));
        assert!(!memo.holds(&saved, &review, memo.from_ms - 1));
        // Another guild generation plans with other keys.
        let stale = guild::request_generation().wrapping_add(1);
        assert!(!guild::with_generation(stale, || memo.holds(
            &saved,
            &review,
            memo.from_ms
        )));

        // While it holds, neither the model nor the wanted key is recalculated.
        let wanted_fresh = saved.wanted_now(&review, 0);
        let mut skipped = false;
        for _ in 0..20 {
            let mut memo = Some(settled(&saved, &mut review));
            let first = saved.wanted(&mut memo, &review, 0).into_owned();
            assert_eq!(first, wanted_fresh);
            let before = PLANS.with(|plans| plans.get());
            let unchanged = review.clone();
            saved.settle(&mut memo, &mut review, 0);
            let again = saved.wanted(&mut memo, &review, 0).into_owned();
            assert_eq!(again, wanted_fresh);
            assert!(review.same_state(&unchanged));
            if PLANS.with(|plans| plans.get()) == before {
                skipped = true;
                break;
            }
        }
        assert!(skipped, "a settled model was planned again");

        // Every input the sampler reads ends the settled state.
        let changes: [fn(&mut Snapshot, &mut Review); 12] = [
            |_, review| review.pulls[3].end_ms += 1,
            |_, review| review.pulls[3].friendly_players = Some(vec![7]),
            |_, review| review.pulls.truncate(11),
            |_, review| {
                let hidden = review.pulls.pop().unwrap();
                review.alternative_pulls.push(hidden)
            },
            |_, review| review.replay.available_seconds += 1,
            |_, review| review.replay.growing = true,
            |_, review| review.content_capability = None,
            |_, review| {
                review.complete_reports.insert("Other".into());
            },
            |_, review| review.content_timing.clear(),
            |_, review| {
                for alignment in review.content_timing.values_mut() {
                    alignment.expires_at += 1
                }
            },
            |saved, _| saved.planned = Some(saved.tickets[0].key.clone()),
            |saved, _| saved.tickets[0].job.progress.completed_units += 1,
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let mut saved = saved.clone();
            let mut review = review.clone();
            let memo = settled(&saved, &mut review);
            assert!(memo.holds(&saved, &review, memo.from_ms));
            assert!(!review.content_timing.is_empty());
            change(&mut saved, &mut review);
            assert!(!memo.holds(&saved, &review, memo.from_ms), "change {index}");
        }
        // The epoch is part of both answers.
        let mut memo = Some(settled(&saved, &mut review));
        let before = PLANS.with(|plans| plans.get());
        let other_epoch = saved.wanted(&mut memo, &review, 1).into_owned();
        assert_eq!(other_epoch, saved.wanted_now(&review, 1));
        saved.settle(&mut memo, &mut review, 1);
        assert!(PLANS.with(|plans| plans.get()) > before + 1);
    }
    #[test]
    fn a_settled_model_ends_at_the_first_expiry_or_pull_end_the_clock_can_reach() {
        let mut review = review();
        let mut saved = Snapshot::default();
        saved.remember(ticket(&review, &review.pulls[0].clone(), 0.0));
        saved.apply_to(&mut review, 0);
        assert!(!review.content_timing.is_empty());
        let from = now_ms();
        // Nothing in reach: only the bounded lifetime ends it.
        assert_eq!(next_deadline(&saved, &review, from), from + SETTLED_MS);
        let mut expiring = saved.clone();
        expiring.tickets[0].job.expires_at = from + 500;
        assert_eq!(next_deadline(&expiring, &review, from), from + 500);
        let mut ending = review.clone();
        ending.alternative_pulls.push(ending.pulls[0].clone());
        ending.alternative_pulls[0].end_ms = from + 300;
        assert_eq!(next_deadline(&expiring, &ending, from), from + 300);
        let mut clock = ending.clone();
        clock.content_timing.values_mut().next().unwrap().expires_at = from + 100;
        assert_eq!(next_deadline(&expiring, &clock, from), from + 100);
        // A time that is due this very millisecond leaves no settled window.
        clock.pulls[0].end_ms = from;
        assert_eq!(next_deadline(&expiring, &clock, from), from);
        // A derived proof expires on its own.
        let (mut bridged, source, recording) = crate::warcraftlogs::prepared::bridge_fixture();
        crate::warcraftlogs::prepared::apply_bridge_fixture(&mut bridged, &source, &recording);
        let derived = bridged
            .content_timing
            .values()
            .find_map(|alignment| alignment.derived.as_ref())
            .expect("the bridge fixture derives a clock")
            .proof
            .expires_at;
        assert_eq!(
            next_deadline(&Snapshot::default(), &bridged, derived - 10),
            derived
        );
        // Times already behind the clock cannot change the answer again.
        assert_eq!(next_deadline(&saved, &review, i64::MAX - 5), i64::MAX);
    }
    #[test]
    fn completed_target_measurement_supersedes_derived_timing_in_one_update() {
        for delta in [0.0, 5.0] {
            let (mut review, source, clock) = crate::warcraftlogs::prepared::bridge_fixture();
            let target = review.pulls[0].clone();
            crate::warcraftlogs::prepared::apply_bridge_fixture(&mut review, &source, &clock);
            let seconds = review
                .content_alignment(&target)
                .unwrap()
                .result
                .video_seconds
                + delta;
            let ticket = measured_ticket(&review, &target, seconds);
            assert!(ticket.alignment().is_some());
            let mut snapshot = Snapshot::default();
            snapshot.remember(ticket);
            snapshot.apply_to(&mut review, 0);
            let exact = review.content_alignment(&target).unwrap();
            assert!(exact.derived.is_none());
            assert_eq!(exact.result.video_seconds, seconds);
            if delta != 0.0 {
                assert!(!review
                    .content_timing
                    .values()
                    .any(|a| a.key.report == target.report && a.derived.is_some()));
            }
        }
    }

    #[test]
    fn mixed_exact_and_derived_archive_timing_does_not_queue_covered_pulls() {
        let (mut review, source, clock) = crate::warcraftlogs::prepared::bridge_fixture();
        let first = review.pulls[0].clone();
        let mut second = first.clone();
        second.id = 99;
        second.start_ms += 500_000;
        second.end_ms += 500_000;
        review.pulls.push(second.clone());
        crate::warcraftlogs::prepared::apply_bridge_fixture(&mut review, &source, &clock);
        let seconds = review
            .content_alignment(&first)
            .unwrap()
            .result
            .video_seconds;
        let mut snapshot = Snapshot::default();
        snapshot.remember(measured_ticket(&review, &first, seconds));
        snapshot.apply_to(&mut review, 0);
        assert!(review.content_alignment(&first).unwrap().derived.is_none());
        assert!(review.content_alignment(&second).unwrap().derived.is_some());
        assert!(snapshot.plan(&review, 0).next.is_none());
        // A real remaining gap is still eligible, without rescanning the earlier
        // covered pull just because it has no viewer-owned ticket.
        review
            .content_timing
            .remove(&(second.report.clone(), second.id));
        assert_eq!(snapshot.plan(&review, 0).next.unwrap().id, second.id);
    }

    #[test]
    fn invalid_target_tickets_cannot_revoke_or_replace_valid_bridge() {
        for (invalid, failed) in
            (0..4).flat_map(|invalid| [false, true].map(|failed| (invalid, failed)))
        {
            let (mut review, source, clock) = crate::warcraftlogs::prepared::bridge_fixture();
            let target = review.pulls[0].clone();
            crate::warcraftlogs::prepared::apply_bridge_fixture(&mut review, &source, &clock);
            let before = review.content_alignment(&target).unwrap().version();
            let mut ticket = measured_ticket(&review, &target, 11680.0);
            if failed {
                ticket.job.status = Status::Failed;
                ticket.job.error = Some("missing_footage".into());
                ticket.job.result = None;
            }
            match invalid {
                0 => ticket.job.expires_at = 1,
                1 => ticket.key.auth_epoch += 1,
                2 => ticket.key.guild_generation = ticket.key.guild_generation.wrapping_add(1),
                _ => {
                    ticket.key.start_ms += 1;
                    ticket.key.end_ms += 1;
                }
            }
            let snapshot = Snapshot {
                tickets: vec![ticket],
                planned: None,
            };
            snapshot.apply_to(&mut review, 0);
            let alignment = review.content_alignment(&target).unwrap();
            assert!(alignment.derived.is_some());
            assert_eq!(alignment.version(), before);
        }
    }

    #[test]
    fn hidden_exact_logger_measurement_is_promoted_above_a_derived_candidate() {
        let (mut review, source, clock) = crate::warcraftlogs::prepared::bridge_fixture();
        let target = review.pulls[0].clone();
        let mut exact = target.clone();
        exact.report = "MeasuredReport01".into();
        exact.start_ms -= 100;
        exact.end_ms -= 100;
        review.pulls.push(exact.clone());
        crate::warcraftlogs::prepared::apply_bridge_fixture(&mut review, &source, &clock);
        assert_eq!(review.pulls[0].report, target.report);
        assert!(review
            .alternative_pulls
            .iter()
            .any(|p| p.report == exact.report));
        let ticket = measured_ticket(&review, &exact, 11671.05);
        let mut snapshot = Snapshot::default();
        snapshot.remember(ticket.clone());
        snapshot.apply_to(&mut review, 0);
        assert_eq!(review.pulls[0].report, exact.report);
        assert_eq!(review.pulls[0].id, exact.id);
        let alignment = review.content_alignment(&exact).unwrap();
        assert_eq!(alignment.key, ticket.key);
        assert!(alignment.derived.is_none());
    }

    #[test]
    fn server_read_flags_choose_the_next_sample_and_silence_the_old_schedule() {
        let mut review = review();
        for (i, pull) in review.pulls.clone().iter().enumerate() {
            let mut alignment = ticket(&review, pull, 0.0).alignment().unwrap();
            alignment.shared_clock = true;
            alignment.needs_read = Some(i == 3);
            review
                .content_timing
                .insert((pull.report.clone(), pull.id), alignment);
        }
        let plan = Snapshot::default().plan(&review, 0);
        assert_eq!(plan.next.as_ref().map(|p| p.id), Some(review.pulls[3].id));
        for alignment in review.content_timing.values_mut() {
            alignment.needs_read = Some(false);
        }
        assert!(Snapshot::default().plan(&review, 0).next.is_none());
        // A report the server has not placed at all still gets its first read,
        // and a pending sample holds everything else.
        let mut other = review.pulls[0].clone();
        other.report = "OtherReport00001".into();
        other.id = 99;
        other.start_ms += 7_200_000;
        other.end_ms += 7_200_000;
        review.pulls.push(other.clone());
        assert_eq!(
            Snapshot::default()
                .plan(&review, 0)
                .next
                .as_ref()
                .map(|p| p.id),
            Some(99)
        );
        let mut saved = Snapshot::default();
        let mut pending = ticket(&review, &other, 0.0);
        pending.job.status = Status::Pending;
        pending.job.result = None;
        saved.remember(pending);
        assert!(saved.plan(&review, 0).next.is_none());
    }

    #[test]
    fn shared_clock_survives_empty_or_unsuccessful_samples_but_excludes_confirmed_gaps() {
        for outcome in [None, Some("alignment_not_found"), Some("missing_footage")] {
            let mut review = review();
            for pull in &review.pulls {
                let mut alignment = ticket(&review, pull, 0.0).alignment().unwrap();
                alignment.shared_clock = true;
                review
                    .content_timing
                    .insert((pull.report.clone(), pull.id), alignment);
            }
            let mut saved = Snapshot::default();
            if let Some(error) = outcome {
                let mut failed = ticket(&review, &review.pulls[5], 0.0);
                failed.job.status = Status::Failed;
                failed.job.result = None;
                failed.job.error = Some(error.into());
                saved.remember(failed);
            }
            saved.apply_to(&mut review, 0);
            assert_eq!(
                review.content_timing.len(),
                if outcome == Some("missing_footage") {
                    11
                } else {
                    12
                }
            );
            assert!(review.content_alignment(&review.pulls[0]).is_some());
            assert_eq!(
                review.content_alignment(&review.pulls[5]).is_none(),
                outcome == Some("missing_footage")
            );
            assert!(review.content_alignment(&review.pulls[11]).is_some());
        }
    }

    #[test]
    fn a_known_server_clock_opens_an_archive_without_new_viewer_jobs_or_extrapolation() {
        let mut review = review();
        for pull in review.pulls.clone() {
            crate::content_alignment::test_set_timing(
                &mut review,
                &pull,
                15.25 + (pull.id - 1) as f64 * 600.0,
            );
        }
        let saved = Snapshot::default();
        let plan = saved.plan(&review, 0);
        assert!(plan.next.is_none());
        assert!(plan.pending.is_none());
        assert!(plan.alignments.is_empty());
        saved.apply_to(&mut review, 0);
        assert_eq!(review.content_timing.len(), 12);
    }

    #[test]
    fn first_then_stable_later_sample_checks_a_continuous_recording() {
        let review = review();
        let mut saved = Snapshot::default();
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 1);
        saved.remember(ticket(&review, &review.pulls[0], 0.0));
        let plan = saved.plan(&review, 0);
        assert_eq!(plan.alignments.len(), 1);
        assert_eq!(plan.alignments[0].seek(0.0), Some(15.25));
        let later = plan.next.unwrap();
        assert!(later.id >= 7);
        saved.planned = Some(Key::new(
            &review.replay,
            &later,
            review.content_capability.as_ref().unwrap(),
            0,
        ));
        let serialized = serde_json::to_vec(&saved).unwrap();
        let restored: Snapshot = serde_json::from_slice(&serialized).unwrap();
        let mut growing_catalogue = review.clone();
        let mut newest = review.pulls.last().unwrap().clone();
        newest.id = 99;
        newest.start_ms += 3600000;
        newest.end_ms += 3600000;
        growing_catalogue.pulls.push(newest);
        assert_eq!(
            restored.plan(&growing_catalogue, 0).next.unwrap().id,
            later.id
        );
        saved.remember(ticket(&review, &later, 0.0));
        let plan = saved.plan(&review, 0);
        assert!(plan.next.is_none());
        assert_eq!(plan.alignments.len(), 2);
        for a in plan.alignments {
            assert_eq!(
                a.seek(0.0),
                Some(15.25 + (a.key.pull_id - 1) as f64 * 600.0)
            );
        }
    }
    #[test]
    fn a_single_later_measurement_only_certifies_its_exact_pull_on_the_client() {
        let review = review();
        let mut saved = Snapshot::default();
        saved.remember(ticket(&review, &review.pulls[5], 0.0));
        let plan = saved.plan(&review, 0);
        assert_eq!(plan.alignments.len(), 1);
        for alignment in plan.alignments {
            assert_eq!(
                alignment.seek(0.0),
                Some(15.25 + (alignment.key.pull_id - 1) as f64 * 600.0)
            );
        }
        assert_eq!(plan.next.unwrap().id, 1);
    }
    #[test]
    fn drift_requests_more_evidence_and_never_interpolates_a_jump() {
        let review = review();
        let mut saved = Snapshot::default();
        saved.remember(ticket(&review, &review.pulls[0], 0.0));
        saved.remember(ticket(&review, &review.pulls[10], 12.0));
        let plan = saved.plan(&review, 0);
        assert_eq!(plan.next.unwrap().id, 6);
        assert_eq!(plan.alignments.len(), 2);
        assert_eq!(plan.alignments.last().unwrap().seek(0.0), Some(6027.25));
        saved.remember(ticket(&review, &review.pulls[5], 12.0));
        let plan = saved.plan(&review, 0);
        assert!(plan.next.unwrap().id < 6);
        assert!(!plan
            .alignments
            .iter()
            .any(|a| (2..6).contains(&a.key.pull_id)));
        assert!(!plan.alignments.iter().any(|a| a.key.pull_id == 12));
    }
    #[test]
    fn missing_footage_is_a_gap_and_terminal_failures_advance_first_sample() {
        let review = review();
        let mut saved = Snapshot::default();
        let mut absent = ticket(&review, &review.pulls[0], 0.0);
        absent.job.status = Status::Failed;
        absent.job.result = None;
        absent.job.error = Some("missing_footage".into());
        saved.remember(absent);
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 12);
        saved.remember(ticket(&review, &review.pulls[1], 0.0));
        saved.remember(ticket(&review, &review.pulls[10], 0.0));
        let mut gap = ticket(&review, &review.pulls[5], 0.0);
        gap.job.status = Status::Failed;
        gap.job.result = None;
        gap.job.error = Some("missing_footage".into());
        saved.remember(gap);
        let plan = saved.plan(&review, 0);
        assert!(!plan
            .alignments
            .iter()
            .any(|a| a.key.pull_id == 1 || a.key.pull_id == 6));
        assert!(!plan.alignments.iter().any(|a| a.key.pull_id == 7));
        assert!(!plan.alignments.iter().any(|a| a.key.pull_id == 12));
        assert_eq!(plan.next.unwrap().id, 7);
        saved.remember(ticket(&review, &review.pulls[6], 0.0));
        let resumed = saved.plan(&review, 0);
        assert!(resumed.next.is_none());
        assert!(!resumed.alignments.iter().any(|a| a.key.pull_id == 6));
        assert!(resumed.alignments.iter().any(|a| a.key.pull_id == 7));
        assert!(resumed.alignments.iter().any(|a| a.key.pull_id == 11));
        assert!(!resumed.alignments.iter().any(|a| a.key.pull_id == 12));
    }
    fn fail(saved: &mut Snapshot, review: &Review, pull: &Pull) {
        let mut failed = ticket(review, pull, 0.0);
        failed.job.status = Status::Failed;
        failed.job.result = None;
        failed.job.error = Some("alignment_not_found".into());
        saved.remember(failed);
    }

    fn review_with_hidden_report_samples() -> (Review, Vec<Pull>) {
        let mut review = review();
        let originals = review.pulls.clone();
        for pull in &originals[1..] {
            let mut duplicate = pull.clone();
            duplicate.report = "CalibratedReport".into();
            duplicate.id += 100;
            duplicate.start_ms -= 500;
            duplicate.end_ms -= 500;
            let mut alignment = ticket(&review, &duplicate, 0.0).alignment().unwrap();
            alignment.shared_clock = true;
            review
                .content_timing
                .insert((duplicate.report.clone(), duplicate.id), alignment);
            review.pulls.push(duplicate);
        }
        review.prefer_verified_pulls();
        assert_eq!(review.pulls.len(), originals.len());
        assert_eq!(review.alternative_pulls.len(), originals.len() - 1);
        (review, originals)
    }

    #[test]
    fn archive_retry_uses_hidden_report_candidates_without_changing_display() {
        let (review, originals) = review_with_hidden_report_samples();
        let visible: Vec<_> = review.pulls.iter().map(|p| (&p.report, p.id)).collect();
        let mut saved = Snapshot::default();
        fail(&mut saved, &review, &originals[0]);
        let next = saved.plan(&review, 0).next.unwrap();
        assert_eq!(
            (next.report.as_str(), next.id),
            (originals[11].report.as_str(), 12)
        );
        assert!(review
            .alternative_pulls
            .iter()
            .any(|p| p.report == next.report && p.id == next.id));
        assert_eq!(next.start_ms, originals[11].start_ms);
        assert_eq!(saved.tickets.len(), 1);
        assert_eq!(
            visible,
            review
                .pulls
                .iter()
                .map(|p| (&p.report, p.id))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn hidden_attempts_share_diversity_history_and_the_report_failure_budget() {
        let (review, originals) = review_with_hidden_report_samples();
        let mut saved = Snapshot::default();
        fail(&mut saved, &review, &originals[0]);
        fail(&mut saved, &review, &originals[11]);
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 6);
        fail(&mut saved, &review, &originals[5]);
        saved.planned = Some(Key::new(
            &review.replay,
            &originals[6],
            review.content_capability.as_ref().unwrap(),
            0,
        ));
        assert!(saved.plan(&review, 0).next.is_none());
        assert_eq!(saved.tickets.len(), MAX_FAILED_SAMPLES);
        let restored: Snapshot =
            serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        assert!(restored.plan(&review, 0).next.is_none());
    }

    #[test]
    fn hidden_pending_sample_survives_coverage_and_prevents_new_work() {
        let (mut review, originals) = review_with_hidden_report_samples();
        let mut saved = Snapshot::default();
        fail(&mut saved, &review, &originals[0]);
        let mut pending = ticket(&review, &originals[11], 0.0);
        pending.job.status = Status::Running;
        pending.job.result = None;
        saved.remember(pending.clone());
        let plan = saved.plan(&review, 0);
        assert_eq!(plan.pending, Some(pending.clone()));
        assert!(plan.next.is_none());
        // A new exact measurement can cover the only displayed gap while the
        // hidden job is active. Keep following the existing job nonetheless.
        saved.remember(ticket(&review, &originals[0], 0.0));
        saved.apply_to(&mut review, 0);
        let plan = saved.plan(&review, 0);
        assert_eq!(plan.pending, Some(pending));
        assert!(plan.next.is_none());
    }

    #[test]
    fn hidden_archive_plan_restores_only_while_its_original_key_is_current() {
        let (review, originals) = review_with_hidden_report_samples();
        let mut saved = Snapshot {
            tickets: vec![],
            planned: Some(Key::new(
                &review.replay,
                &originals[5],
                review.content_capability.as_ref().unwrap(),
                0,
            )),
        };
        let restored: Snapshot =
            serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        assert_eq!(restored.plan(&review, 0).next.unwrap().id, 6);
        saved.planned.as_mut().unwrap().start_ms += 1;
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 1);
        saved.planned.as_mut().unwrap().start_ms -= 1;
        fail(&mut saved, &review, &originals[0]);
        // A stale, unsubmitted adjacent choice cannot override the diversified
        // retry learned from the visible failure.
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 12);
    }

    #[test]
    fn covered_archive_does_not_sample_hidden_reports_or_restore_their_plans() {
        let (mut review, originals) = review_with_hidden_report_samples();
        let mut saved = Snapshot {
            tickets: vec![],
            planned: Some(Key::new(
                &review.replay,
                &originals[5],
                review.content_capability.as_ref().unwrap(),
                0,
            )),
        };
        saved.remember(ticket(&review, &originals[0], 0.0));
        saved.apply_to(&mut review, 0);
        assert!(saved.plan(&review, 0).next.is_none());
        assert!(review.content_alignment(&originals[0]).is_some());
        assert!(review.content_alignment(&originals[5]).is_none());
        // An expired exact ticket cannot keep an otherwise uncovered report
        // ready through the retained clone of its alignment.
        saved.tickets[0].job.expires_at = 1;
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 6);
        // Entirely hidden reports also create no work when all displayed pulls
        // belong to another calibrated logger.
        review.pulls.retain(|pull| pull.id != originals[0].id);
        saved.tickets.clear();
        assert!(saved.plan(&review, 0).next.is_none());
    }

    #[test]
    fn hidden_measurement_establishes_its_own_clock_without_reordering_pulls() {
        let (mut review, originals) = review_with_hidden_report_samples();
        let visible = serde_json::to_value(&review.pulls).unwrap();
        let mut saved = Snapshot::default();
        fail(&mut saved, &review, &originals[0]);
        let measured = ticket(&review, &originals[11], 0.0);
        saved.remember(measured.clone());
        saved.apply_to(&mut review, 0);
        assert_eq!(serde_json::to_value(&review.pulls).unwrap(), visible);
        assert!(review.content_alignment(&originals[11]).is_some());
        assert!(review.content_alignment(&originals[0]).is_none());
        assert!(saved.plan(&review, 0).next.is_none());
        let clock_from = |alignment: &Alignment| RecordingClock {
            report_start_ms: alignment.key.report_start_ms,
            report_seconds: (alignment.key.start_ms - alignment.key.report_start_ms) as f64
                / 1000.0,
            video_seconds: alignment.result.video_seconds,
            uncertainty_seconds: alignment.result.uncertainty_seconds,
            evidence_hash: alignment.result.evidence_hash.clone(),
            algorithm_revision: alignment.key.algorithm_revision.clone(),
            timeline: alignment.timeline.clone(),
            timeline_hash: alignment.timeline_hash.clone(),
            expires_at: alignment.expires_at,
        };
        let own_clock = clock_from(&measured.alignment().unwrap());
        let other_clock = clock_from(review.content_alignment(&review.pulls[1]).unwrap());
        crate::warcraftlogs::prepared::clocks(&mut review, None, 0, |key, _| {
            RecordingLookup::Valid(if key.report == originals[0].report {
                own_clock.clone()
            } else {
                other_clock.clone()
            })
        });
        saved.apply_to(&mut review, 0);
        assert_eq!(serde_json::to_value(&review.pulls).unwrap(), visible);
        assert!(
            review
                .content_alignment(&originals[0])
                .unwrap()
                .shared_clock
        );
        assert!(saved.plan(&review, 0).next.is_none());
        assert_eq!(saved.tickets.len(), 2);
    }

    #[test]
    fn live_drift_sampling_keeps_its_existing_visible_candidate_set() {
        let mut review = review();
        review.replay.growing = true;
        let hidden = review.pulls[11].clone();
        review.pulls.truncate(1);
        review.alternative_pulls.push(hidden);
        let mut saved = Snapshot::default();
        fail(&mut saved, &review, &review.pulls[0]);
        assert!(saved.plan(&review, 0).next.is_none());
    }

    #[test]
    fn retries_cover_changed_lineups_instead_of_three_adjacent_pulls() {
        let mut review = review();
        for (index, pull) in review.pulls.iter_mut().enumerate() {
            pull.friendly_players = Some(match index {
                0..=3 => vec![1, 2],
                4..=7 => vec![1, 3],
                _ => vec![4, 5],
            });
        }
        let mut saved = Snapshot::default();
        let mut tried = Vec::new();
        for _ in 0..MAX_FAILED_SAMPLES {
            let next = saved.plan(&review, 0).next.unwrap();
            tried.push(next.id);
            fail(&mut saved, &review, &next);
        }
        assert_eq!(tried, [1, 12, 6]);
        assert!(saved.plan(&review, 0).next.is_none());
        assert_eq!(saved.tickets.len(), 3);
        assert!(saved.plan(&review, 0).alignments.is_empty());
    }

    #[test]
    fn retry_lineup_novelty_uses_all_attempts_before_encounter_and_time() {
        let mut review = review();
        for pull in &mut review.pulls {
            pull.friendly_players = Some(vec![1, 2]);
        }
        review.pulls[11].friendly_players = Some(vec![3, 4]);
        review.pulls[5].friendly_players = Some(vec![4, 5]);
        review.pulls[1].encounter += 1;
        let mut saved = Snapshot::default();
        fail(&mut saved, &review, &review.pulls[0]);
        fail(&mut saved, &review, &review.pulls[11]);
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 6);
        review.pulls.reverse();
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 6);
    }

    #[test]
    fn retry_participant_ids_from_other_reports_do_not_change_this_lineup() {
        let mut review = review();
        for pull in &mut review.pulls {
            pull.friendly_players = Some(vec![1, 2]);
        }
        review.pulls[5].friendly_players = Some(vec![1, 3]);
        review.pulls[11].friendly_players = Some(vec![1, 4]);
        let mut saved = Snapshot::default();
        fail(&mut saved, &review, &review.pulls[0]);
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 12);
        // Actor 4 in a different report is unrelated to actor 4 here.
        let mut unrelated = review.pulls[0].clone();
        unrelated.report = "QrStUvWxYz123456".into();
        unrelated.friendly_players = Some(vec![4]);
        review.pulls.push(unrelated.clone());
        fail(&mut saved, &review, &unrelated);
        let next = saved.plan(&review, 0).next.unwrap();
        assert_eq!(next.report, review.pulls[0].report);
        assert_eq!(next.id, 12);
    }

    #[test]
    fn unknown_attendance_falls_back_to_encounter_then_time_without_exclusions() {
        let mut review = review();
        let mut saved = Snapshot::default();
        fail(&mut saved, &review, &review.pulls[0]);
        // No known attempted lineup means that a candidate's known roster
        // cannot supply evidence that its participants are new.
        review.pulls[1].friendly_players = Some(vec![20, 21, 22]);
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 12);
        review.pulls[3].encounter += 1;
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 4);
        fail(&mut saved, &review, &review.pulls[3]);
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 12);
        assert_eq!(review.pulls.len(), 12);
    }

    #[test]
    fn same_lineup_and_encounter_retries_spread_over_time_with_earliest_ties() {
        let mut review = review();
        for pull in &mut review.pulls {
            pull.friendly_players = Some(vec![1, 2]);
        }
        let mut saved = Snapshot::default();
        fail(&mut saved, &review, &review.pulls[0]);
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 12);
        fail(&mut saved, &review, &review.pulls[11]);
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 6);
    }

    #[test]
    fn restored_unsubmitted_retry_cannot_override_new_diversity_evidence() {
        let review = review();
        let mut saved = Snapshot::default();
        fail(&mut saved, &review, &review.pulls[0]);
        saved.planned = Some(Key::new(
            &review.replay,
            &review.pulls[1],
            review.content_capability.as_ref().unwrap(),
            0,
        ));
        let mut saved: Snapshot =
            serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 12);
        saved.remember(ticket(&review, &review.pulls[11], 0.0));
        let plan = saved.plan(&review, 0);
        assert!(plan.next.is_none(), "Keep a successful retry as the anchor");
        assert_eq!(plan.alignments.len(), 1);
        assert_eq!(plan.alignments[0].key.pull_id, 12);
        assert_eq!(saved.tickets.len(), 2, "Retain the old failure receipt");
    }

    #[test]
    fn pending_retry_survives_a_more_diverse_catalogue() {
        let mut review = review();
        let mut saved = Snapshot::default();
        fail(&mut saved, &review, &review.pulls[0]);
        let mut pending = ticket(&review, &review.pulls[1], 0.0);
        pending.job.status = Status::Running;
        pending.job.result = None;
        saved.remember(pending.clone());
        review.pulls[11].friendly_players = Some(vec![30, 31]);
        review.pulls[11].encounter += 1;
        let plan = saved.plan(&review, 0);
        assert!(plan.next.is_none());
        assert_eq!(plan.pending, Some(pending));
        assert_eq!(saved.tickets.len(), 2);
    }

    #[test]
    fn repeated_no_matches_stop_archives_and_resume_only_in_a_new_live_window() {
        let mut review = review();
        let mut saved = Snapshot::default();
        for pull in review.pulls.iter().take(MAX_FAILED_SAMPLES) {
            let mut failed = ticket(&review, pull, 0.0);
            failed.job.status = Status::Failed;
            failed.job.result = None;
            failed.job.error = Some("alignment_not_found".into());
            saved.remember(failed);
        }
        saved.planned = Some(Key::new(
            &review.replay,
            &review.pulls[3],
            review.content_capability.as_ref().unwrap(),
            0,
        ));
        assert!(saved.plan(&review, 0).next.is_none());
        assert!(saved.plan(&review, 0).alignments.is_empty());
        // Repeated refreshes and serialization cannot restart the exhausted search.
        let saved: Snapshot =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert!(saved.plan(&review, 0).next.is_none());
        review.replay.growing = true;
        // Tickets must refer to the same recording identity (including growing).
        let mut live = Snapshot::default();
        for pull in review.pulls.iter().take(MAX_FAILED_SAMPLES) {
            let mut failed = ticket(&review, pull, 0.0);
            failed.job.status = Status::Failed;
            failed.job.result = None;
            failed.job.error = Some("alignment_not_found".into());
            live.remember(failed);
        }
        assert!(live.plan(&review, 0).next.is_none());
        let mut later = review.pulls[0].clone();
        later.id = 99;
        later.start_ms += LIVE_INTERVAL_MS;
        later.end_ms += LIVE_INTERVAL_MS;
        review.pulls.push(later);
        assert_eq!(live.plan(&review, 0).next.unwrap().id, 99);
    }

    #[test]
    fn unsuccessful_search_does_not_discard_a_known_offset() {
        for error in ["alignment_not_found", "budget_exhausted"] {
            let review = review();
            let mut saved = Snapshot::default();
            saved.remember(ticket(&review, &review.pulls[0], 0.0));
            let mut failed = ticket(&review, &review.pulls[5], 0.0);
            failed.job.status = Status::Failed;
            failed.job.result = None;
            failed.job.error = Some(error.into());
            saved.remember(failed);
            let plan = saved.plan(&review, 0);
            assert_eq!(plan.alignments.len(), 1);
            assert_eq!(plan.alignments[0].seek(0.0), Some(15.25));
            assert!(plan.alignments.iter().any(|a| a.key.pull_id == 1));
            assert!(!plan.alignments.iter().any(|a| a.key.pull_id == 11));
        }
    }

    #[test]
    fn reports_cannot_borrow_offsets_or_count_overlapping_samples_as_later() {
        let mut review = review();
        let mut saved = Snapshot::default();
        saved.remember(ticket(&review, &review.pulls[0], 0.0));
        saved.remember(ticket(&review, &review.pulls[10], 0.0));
        let mut other = review.pulls[1].clone();
        other.report = "QrStUvWxYz123456".into();
        review.pulls.push(other.clone());
        let plan = saved.plan(&review, 0);
        assert_eq!(plan.next.unwrap().report, other.report);
        assert!(!plan.alignments.iter().any(|a| a.key.report == other.report));
        let mut duplicate = review.pulls[0].clone();
        duplicate.id = 99;
        review.pulls.push(duplicate.clone());
        let mut one = Snapshot::default();
        one.remember(ticket(&review, &review.pulls[0], 0.0));
        one.remember(ticket(&review, &duplicate, 0.0));
        let plan = one.plan(&review, 0);
        assert!(plan.next.unwrap().start_ms >= review.pulls[0].end_ms);
        assert_eq!(plan.alignments.len(), 2);
    }
    #[test]
    fn pending_live_drift_check_does_not_create_a_viewer_offset() {
        let mut review = review();
        review.replay.growing = true;
        let mut later = review.pulls[0].clone();
        later.id = 42;
        later.start_ms += 2 * LIVE_INTERVAL_MS;
        later.end_ms = later.start_ms + 143_000;
        review.pulls.push(later.clone());
        let mut saved = Snapshot::default();
        saved.remember(ticket(&review, &review.pulls[0], 0.0));
        let mut pending = ticket(&review, &later, 0.0);
        pending.job.status = Status::Running;
        pending.job.result = None;
        saved.remember(pending.clone());
        let plan = saved.plan(&review, 0);
        assert_eq!(plan.pending, Some(pending));
        assert!(plan.next.is_none());
        assert!(!plan.alignments.iter().any(|a| a.key.pull_id == 42));
    }
    #[test]
    fn live_sampling_checks_after_two_hours_without_client_extrapolation() {
        let mut review = review();
        review.replay.growing = true;
        let mut extra = review.pulls.last().unwrap().clone();
        extra.id = 13;
        extra.start_ms = review.pulls[0].start_ms + LIVE_INTERVAL_MS;
        extra.end_ms = extra.start_ms + 180000;
        let mut saved = Snapshot::default();
        saved.remember(ticket(&review, &review.pulls[0], 0.0));
        assert!(saved.plan(&review, 0).next.is_none());
        review.pulls.push(extra.clone());
        assert_eq!(saved.plan(&review, 0).next.unwrap().id, 13);
        let plan = saved.plan(&review, 0);
        assert!(!plan.alignments.iter().any(|a| a.key.pull_id == 13));
        saved.remember(ticket(&review, &extra, 0.0));
        assert!(saved.plan(&review, 0).next.is_none());
    }
    #[test]
    fn expiry_account_and_media_changes_remove_exact_viewer_timing() {
        let review = review();
        let mut saved = Snapshot::default();
        let mut first = ticket(&review, &review.pulls[0], 0.0);
        first.job.expires_at = now_ms() + 60000;
        let expiry = first.job.expires_at;
        saved.remember(first);
        saved.remember(ticket(&review, &review.pulls[10], 0.0));
        assert_eq!(saved.plan(&review, 0).alignments[0].expires_at, expiry);
        assert!(saved.plan(&review, 1).alignments.is_empty());
        let mut changed = review.clone();
        changed.replay.timeline_revision = Some("f".repeat(64));
        assert!(saved.plan(&changed, 0).alignments.is_empty());
        saved.tickets[0].job.expires_at = 1;
        let plan = saved.plan(&review, 0);
        assert_eq!(plan.alignments.len(), 1);
        assert!(plan.alignments.iter().all(|a| a.expires_at > now_ms()));
        assert_eq!(plan.alignments[0].seek(0.0), Some(6015.25));
    }
    #[test]
    fn pending_samples_survive_catalogue_refresh_and_do_not_queue_other_pulls() {
        let review = review();
        let mut saved = Snapshot::default();
        let mut job = ticket(&review, &review.pulls[0], 0.0);
        job.job.status = Status::Pending;
        job.job.result = None;
        saved.remember(job.clone());
        let plan = saved.plan(&review, 0);
        assert!(plan.next.is_none());
        assert_eq!(plan.pending, Some(job));
    }
}

#[cfg(test)]
pub(crate) fn test_samples(review: &Review, epoch: u64) -> Snapshot {
    let mut saved = Snapshot::default();
    let first = review.pulls.iter().map(|p| p.start_ms).min().unwrap();
    for pull in &review.pulls {
        let (_, _, _, mut ticket) = test_ticket();
        ticket.key = Key::new(
            &review.replay,
            pull,
            review.content_capability.as_ref().unwrap(),
            epoch,
        );
        let scope = ticket.job.scope.as_mut().unwrap();
        scope.provider = review.replay.provider.clone();
        scope.video_id = review.replay.video_id.clone();
        scope.report = pull.report.clone();
        scope.pull_id = pull.id;
        scope.duration_seconds = ticket.key.duration();
        scope.timeline.provider = review.replay.provider.clone();
        scope.timeline.video_id = review.replay.video_id.clone();
        scope.timeline.revision = review.replay.timeline_revision.clone().unwrap();
        scope.timeline_revision = scope.timeline.revision.clone();
        scope.timeline.duration_seconds = review.replay.available_seconds as f64;
        scope.timeline.raw_started_at_ms = review.replay.start_ms().ok();
        let result = ticket.job.result.as_mut().unwrap();
        result.video_seconds = 15.25 + (pull.start_ms - first) as f64 / 1000.0;
        result.seek_video_seconds = result.video_seconds;
        result.coverage.fight_end_seconds = ticket.key.duration();
        ticket
            .job
            .validate(&ticket.key, &ticket.guild_id, &ticket.member_hash, None)
            .unwrap();
        saved.remember(ticket);
    }
    saved
}
