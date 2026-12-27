//! Room made for a larger size. A Mac that runs a smaller job, with more of them assigned for the slot beside it,
//! may never be empty enough for a larger one: every slot that frees is taken by the next small job, the larger
//! job waits in line, and GitHub takes it back after five minutes and hands it out again, for hours.
//!
//! So once a job of a size larger than every machine that runs waits in line for the room those machines hold, no
//! other size starts until it does: the budget holds them back ([`cf_budget::Budget::make_room`]) and puts it first
//! in line. Its scale set keeps offering a place in line while GitHub has taken the job back, so that GitHub hands
//! it here again. A size whose polls have found no room for long is offered that place before any of its jobs is
//! assigned, since none would be otherwise. Both only for a scale set no headless host serves (see below). Room is
//! made for one size at a time, for as long as a job that waits holds the host at most
//! ([`cf_budget::Settings::hold_wait`], 2 minutes unless set): room made longer left memory idle while jobs of other
//! sizes waited. A size passed that way for [`PASSED_LIMIT`], whichever of its jobs waited,
//! has room made again until one starts, for [`MAKE_ROOM_LIMIT`] at most, so that no size starves. A size the empty
//! Mac cannot run is never offered a place.
//!
//! A headless host is one of many that serve the same jobs. One that offers a place while it is full wins the job
//! from those with room, holds back its other sizes for it, and loses it when GitHub takes it back five minutes
//! later. So a headless host makes room, and offers a place, only for the size the console names it
//! ([`Making::name`]): the console sees every host and names one, for a size none has room for.
//!
//! A deploy has no room made for it: one that waits here goes first in line and holds the host by itself
//! ([`cf_budget::Budget::line`]), so the next room any machine frees is its own. What it needs is to be here: GitHub
//! hands the room a machine leaves to the next job of that machine's own scale set as the job ends, before a deploy
//! set's poll can show it, so on a host the queue keeps full a deploy waiting at GitHub never gets in. So a deploy size
//! gets its place in line whatever sizes the host runs, one at a time, and on a host that overcommits its CPUs also
//! when only the vCPUs our machines book keep it out; on a headless host, as for any size, only when the console names
//! it. All of that goes for a merge size (`cf-merge-4g` and the like) too.
//!
//! A Mac decides alone only for the scale sets no headless host serves ([`Reach::Alone`]: a host label such as
//! `cf-macos`, or macOS machines). The others' jobs ([`Reach::Pool`]) a host of the pool may run at once, so for them
//! a Mac is one of the pool: their polls get a place only for the size the console names, and room made for one of
//! their jobs that cannot start lasts while GitHub leaves it here, never after GitHub took it back. Room made for
//! another size, such as a cf-6g behind a deploy that waits ([`Making::check`] passes over deploys), withholds a named
//! deploy size's place for as long as it is made, 2 minutes or 30 when made again; the deploy already waiting is
//! unhurt, and the console names no size to a Mac today.

use cf_budget::{Budget, Millis, Now, Refusal, Settings, Size, Status, Waiting};

use crate::traits::Reach;

/// How long room is made for a size passed for [`PASSED_LIMIT`] at most. Then none is made, and no place offered,
/// for as long again, as after any room that could not be made.
pub const MAKE_ROOM_LIMIT: Millis = Millis::mins(30);

/// How long jobs of a size may be passed, each once it held the host for [`cf_budget::Settings::hold_wait`], before
/// room is made for the size again, until one of it starts.
pub const PASSED_LIMIT: Millis = Millis::mins(10);

/// How long the polls of a size must have found no room before its scale set offers a place in line.
pub const STARVED_AFTER: Millis = Millis::mins(10);

/// How long room is made for a job GitHub took back before it is given up: GitHub hands the job out again at once
/// to a scale set that offers a place, so one that does not come back was cancelled or went elsewhere.
pub const TAKEN_BACK_WAIT: Millis = Millis::mins(2);

/// How long an empty Mac on which the size still lacks memory makes room before it gives up: what else runs on the
/// Mac holds it, and no machine of the Runner's that ends can free it.
pub const NO_ROOM_WAIT: Millis = Millis::mins(2);

/// Room being made for one size.
#[derive(Clone, Copy, Debug)]
struct Room {
    size: Size,
    /// When it began.
    since: Millis,
    /// Since when no job of the size waits in line: GitHub took it back.
    alone: Option<Millis>,
    /// Since when the Mac holds none of its own machines and the size still lacks memory.
    empty: Option<Millis>,
    /// Made because the size was passed for [`PASSED_LIMIT`]: it lasts past the hold, until one starts.
    again: bool,
    /// Whether every job of the size it was made for is one a headless host could run too ([`Waiting::pool`]): once
    /// GitHub took them back, a host that decides alone gives the room up at once, unless the console names the size.
    /// One job of a set only hosts like it serve keeps the room as for any job GitHub took back.
    pool: bool,
}

/// How long a size passed is still counted so, and room made for it again still made, with none of its jobs in line:
/// as long as the scaler offers a place in line to a job GitHub took back ([`crate::scaler::PLACE_LIMIT`]), so that
/// a take-back, a withdrawn place and GitHub handing the job here again lose neither.
pub const AWAY_LIMIT: Millis = Millis::secs(crate::scaler::PLACE_LIMIT.as_secs());

/// Since when jobs of a size have been passed, and when one of its jobs was last in line.
#[derive(Clone, Copy, Debug)]
struct Passed {
    since: Millis,
    seen: Millis,
}

/// For which size room is made, and what decides when it is.
#[derive(Debug, Default)]
pub struct Making {
    room: Option<Room>,
    /// Until when no room is made after room that could not be made was given up.
    resting: Option<Millis>,
    /// Since when each size's polls have found no room.
    starved: [Option<Millis>; Size::EVERY.len()],
    /// Since when jobs of each size have been passed, across their places in line and GitHub's take-backs, deploy sizes
    /// too, in the order of [`Size::EVERY`].
    passed: [Option<Passed>; Size::EVERY.len()],
    /// The size the console named this host to make room for: on a headless host, and on a Mac for the scale sets a
    /// headless host serves too ([`Reach::Pool`]), the only one it offers a place for.
    named: Option<Size>,
}

/// What a poll of one size offers GitHub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offered {
    /// This many machines of the size fit now.
    Free(u32),
    /// None fits now, but a job of the size gets a place in line ([`Making::place`]).
    Place,
    /// Nothing.
    Nothing,
}

impl Making {
    fn size(&self) -> Option<Size> {
        self.room.map(|room| room.size)
    }

    /// Whether room is made again for `size` now: its jobs were passed for [`PASSED_LIMIT`].
    pub fn makes_room_again(&self, size: Size) -> bool {
        self.room.is_some_and(|room| room.again && room.size == size)
    }

    /// The size the console names this host to make room for, or none. Says whether that changed.
    pub fn name(&mut self, size: Option<Size>) -> bool {
        let changed = std::mem::replace(&mut self.named, size) != size;
        if changed {
            match size {
                Some(size) => tracing::info!(
                    size = size.label(),
                    "the console names this host to make room for a size no host has room for"
                ),
                None => tracing::info!("the console names this host to make room for no size"),
            }
        }
        changed
    }

    /// Before every decision of the budget's: makes room for the first job in line that waits for room the Mac's
    /// own machines hold, all of them smaller; gives up room that has been made for too long, for a job GitHub took
    /// back and did not hand here again, or on an empty Mac that has no room for the size anyway; and tells the
    /// budget what room is made for.
    pub fn check(&mut self, budget: &mut Budget, now: Now) {
        // One look at the budget serves all that follows.
        let status = (self.room.is_some() || budget.waiting() > 0 || self.passed.iter().any(Option::is_some))
            .then(|| budget.status(now));
        if let Some(status) = &status {
            self.note_passed(budget.settings(), status, now);
        }
        let rests = self.rests(now);
        let named = self.named;
        let again = Size::EVERY.map(|size| {
            self.passed[size.index()].is_some_and(|passed| now.elapsed.since(passed.since) >= PASSED_LIMIT)
        });
        match (&mut self.room, status) {
            (Some(room), Some(status)) => {
                let size = room.size;
                // What keeps its job waiting, or one more machine of the size from starting while GitHub has the
                // job back.
                // The one room is made for: the first of the size that still holds the host, else the first of the
                // size. One cut before it (`overdue`) ends no room made for a later one.
                let mut of_size = status.waiting.iter().filter(|waiter| waiter.size == size);
                let waiter = of_size
                    .clone()
                    .find(|waiter| !overdue(budget.settings(), waiter))
                    .or_else(|| of_size.next());
                let why = waiter.map_or_else(|| budget.fits(now, size).err(), |waiter| waiter.why);
                let short = matches!(why, Some(Refusal::Memory { .. }));
                room.alone = match waiter {
                    Some(_) => None,
                    None => room.alone.or(Some(now.elapsed)),
                };
                room.pool &= status
                    .waiting
                    .iter()
                    .filter(|waiter| waiter.size == size)
                    .all(|waiter| waiter.pool);
                room.empty = if short && status.slots.is_empty() {
                    room.empty.or(Some(now.elapsed))
                } else {
                    None
                };
                let past = |since: Option<Millis>, wait: Millis| {
                    since.is_some_and(|at| now.elapsed.since(at) >= wait)
                };
                let end = if budget.settings().can_run(size).is_err() {
                    Some((false, "the settings no longer run this size"))
                } else if !may_make(budget.settings(), named, size, Reach::Alone) {
                    Some((
                        false,
                        "the console no longer names this host to make room for this size",
                    ))
                } else if room.again && past(Some(room.since), MAKE_ROOM_LIMIT) {
                    Some((true, "room was made for half an hour and is still not there"))
                } else if !room.again
                    && (past(Some(room.since), budget.settings().hold_wait)
                        || waiter.is_some_and(|waiter| overdue(budget.settings(), waiter)))
                {
                    // No rest: the job cut holds the host no more, and room is never made for it again, but another
                    // that waited less may have room made for it at once.
                    Some((
                        false,
                        "room was made for as long as a waiting job holds the host: others may have room",
                    ))
                } else if room.alone.is_some()
                    && !may_make(budget.settings(), named, size, Reach::from(room.pool))
                {
                    // A host of the pool may run the job now: making room to win it again would take it from one.
                    Some((
                        false,
                        "GitHub took the job back and a host of the pool may run it: none is held back to win it again",
                    ))
                } else if past(room.empty, NO_ROOM_WAIT) {
                    Some((
                        true,
                        "the host is empty and still has no room: what else runs on it holds the memory",
                    ))
                } else if past(room.alone, if room.again { AWAY_LIMIT } else { TAKEN_BACK_WAIT }) {
                    Some((false, "GitHub took the job back and did not hand it here again"))
                } else {
                    None
                };
                if let Some((rest, why)) = end {
                    tracing::warn!(
                        size = size.label(),
                        why,
                        "no more room is made for this size: the others start again"
                    );
                    self.room = None;
                    if rest {
                        self.resting = Some(now.elapsed.plus(MAKE_ROOM_LIMIT));
                    }
                }
            }
            // Room is made only beside machines of the Mac's own ([`worth`]).
            (None, Some(status)) if budget.waiting() > 0 && budget.slots() > 0 && !rests => {
                // The first in line waits for what keeps it out; those behind it, for it. Only room it waits for
                // is room to make: not a hold, a trouble or a Mac that calms down.
                let mut line = status.waiting.iter().filter(|waiter| !waiter.never).peekable();
                let first = match line.peek() {
                    Some(first) if held_back(budget.settings(), first.why) => line.find(|waiter| {
                        // A deploy or a merge job that waits holds the host by itself, first in line: room made for it
                        // would add a hold only once GitHub took it back, when nothing is here to hold for.
                        !waiter.size.goes_ahead()
                            && may_make(budget.settings(), named, waiter.size, Reach::Alone)
                            && worth(budget.settings(), &status, waiter.size)
                            && (!overdue(budget.settings(), waiter) || again[waiter.size.index()])
                    }),
                    _ => None,
                };
                if let Some(waiter) = first {
                    let again = again[waiter.size.index()];
                    let limit = if again {
                        MAKE_ROOM_LIMIT
                    } else {
                        budget.settings().hold_wait
                    };
                    tracing::info!(
                        size = waiter.size.label(),
                        limit_s = limit.0 / 1000,
                        "a job of this size waits for room the smaller ones keep taking: none of them starts until it does"
                    );
                    self.room = Some(Room {
                        size: waiter.size,
                        since: now.elapsed,
                        alone: None,
                        empty: None,
                        again,
                        pool: status
                            .waiting
                            .iter()
                            .filter(|other| other.size == waiter.size)
                            .all(|other| other.pool),
                    });
                }
            }
            _ => {}
        }
        budget.make_room(self.size());
    }

    /// A machine of `size` got its slot: the room is made, and the budget lets the other sizes start again.
    pub fn started(&mut self, budget: &mut Budget, size: Size) {
        self.passed[size.index()] = None;
        if self.size() == Some(size) {
            tracing::info!(
                size = size.label(),
                "the room is made: a machine of this size starts, and the others may again"
            );
            self.room = None;
            budget.make_room(None);
        }
    }

    /// What the poll of a scale set of `size` and `reach` offers GitHub: as many machines as fit, or a place in line
    /// ([`Making::place`]).
    pub fn offer(&mut self, budget: &Budget, now: Now, size: Size, reach: Reach) -> Offered {
        let at = size.index();
        let free = budget.free_of(now, size);
        if free > 0 {
            self.starved[at] = None;
            return Offered::Free(free);
        }
        self.starved[at].get_or_insert(now.elapsed);
        match budget.fits(now, size) {
            Err(why) if self.place(budget, now, size, why, reach) => Offered::Place,
            _ => Offered::Nothing,
        }
    }

    /// Whether the poll of a scale set of `size` and `reach`, of which no machine fits for `why`, offers a place in
    /// line: the size room is made for, while GitHub has taken its job back; or a size whose polls have found no room
    /// for [`STARVED_AFTER`], for which room would be made ([`Making::check`]) once a job of it waits. Only where room
    /// may be made for the set's jobs ([`may_make`]): on a headless host, and for a set of [`Reach::Pool`] anywhere,
    /// only for the size the console names, and then at once.
    pub fn place(&self, budget: &Budget, now: Now, size: Size, why: Refusal, reach: Reach) -> bool {
        let settings = budget.settings();
        if !may_make(settings, self.named, size, reach) {
            return false;
        }
        if let Some(room) = self.room {
            return room.size == size && room.alone.is_some();
        }
        // The console names a size once none of the hosts had room for it long enough: this host need not have
        // found none for as long itself.
        let starved = ((settings.headless || reach.pool()) && self.named == Some(size))
            || self.starved[size.index()].is_some_and(|since| now.elapsed.since(since) >= STARVED_AFTER);
        // A deploy kept out by the vCPUs our machines book gets its place on a host that overcommits its CPUs too:
        // those come back as our machines end, and once here it goes first in line for them. Not one kept out by how
        // busy the cores are or how long machines wait for them: our machines ending need not bring those back.
        let held =
            held_back(settings, Some(why)) || (size.goes_ahead() && matches!(why, Refusal::Cpus { .. }));
        if !starved || self.rests(now) || !held || budget.slots() == 0 {
            return false;
        }
        let status = budget.status(now);
        // A deploy has one place at a time: one that waits here holds the host itself, with no room made for it
        // ([`Making::check`]), and the next freed room is its own. Another job of the size goes to the next host. The
        // place is by size, across scale sets: a deploy of one repository that waits withholds it from another
        // repository's deploy set of the same size, so deploys of one size get in one at a time on each host.
        if size.goes_ahead() && status.waiting.iter().any(|waiter| waiter.size == size) {
            return false;
        }
        // A job of another size that waits has room made for it already ([`Making::check`]), unless it is one to make
        // none for, which this is not either.
        worth(budget.settings(), &status, size)
    }

    /// Notes the sizes whose jobs are passed now: one waited the hold and holds the host no more, for room that
    /// making room frees. A size none of whose jobs has been in line for [`AWAY_LIMIT`] is passed no more.
    fn note_passed(&mut self, settings: &Settings, status: &Status, now: Now) {
        for size in Size::EVERY {
            let mut in_line = status
                .waiting
                .iter()
                .filter(|waiter| waiter.size == size && !waiter.never);
            let passed = &mut self.passed[size.index()];
            if in_line
                .clone()
                .any(|waiter| !waiter.holds && overdue(settings, waiter) && held_back(settings, waiter.why))
            {
                passed.get_or_insert(Passed {
                    since: now.elapsed,
                    seen: now.elapsed,
                });
            }
            if let Some(passed) = passed
                && in_line.next().is_some()
            {
                passed.seen = now.elapsed;
            }
            if passed.is_some_and(|passed| now.elapsed.since(passed.seen) >= AWAY_LIMIT) {
                *passed = None;
            }
        }
    }

    fn rests(&self, now: Now) -> bool {
        self.resting.is_some_and(|until| now.elapsed < until)
    }
}

/// Whether room may be made, and a place offered, for a job of `size` of a scale set of `reach` here: for the size the
/// console names (`named`) on every host; and on a Mac, which decides alone, for every size of a set only hosts like
/// it serve ([`Reach::Alone`]). A set a headless host could serve too ([`Reach::Pool`]) is one of the pool's on a Mac
/// as well. Room made for a pool set's job that GitHub assigned here, through room that was there when offered, is
/// kept while the job waits here ([`Making::check`] asks with [`Reach::Alone`] then), never after GitHub took it back.
fn may_make(settings: &Settings, named: Option<Size>, size: Size, reach: Reach) -> bool {
    named == Some(size) || (!settings.headless && reach == Reach::Alone)
}

/// Whether the job that waits holds the host no longer: it waited [`Settings::hold_wait`], and room made for it would
/// hold the host for it.
fn overdue(settings: &Settings, waiter: &Waiting) -> bool {
    waiter.waited >= settings.hold_wait
}

/// Whether what keeps a machine out is what the Mac's own machines, or the jobs in line, hold: room that making room
/// frees. Not a hold, a trouble, the person or a Mac that calms down. Nor, on a host that overcommits its CPUs, its
/// CPUs: a job that lacks only those holds nobody back there ([`Settings::overcommits`]).
fn held_back(settings: &Settings, why: Option<Refusal>) -> bool {
    if settings.overcommits()
        && matches!(
            why,
            Some(Refusal::Cpus { .. } | Refusal::CpusBusy { .. } | Refusal::CpusWaiting { .. })
        )
    {
        return false;
    }
    matches!(
        why,
        Some(
            Refusal::Memory { .. }
                | Refusal::Full { .. }
                | Refusal::Cpus { .. }
                | Refusal::CpusBusy { .. }
                | Refusal::Machines { .. }
                | Refusal::AssignedFirst { .. }
        )
    )
}

/// Whether making room for `size`, or offering it a place, is worth it: the Mac holds machines of its own, every one
/// smaller, so that none that ends leaves its room to a job of the size by itself, and the Mac would run one without
/// them.
///
/// For a deploy, whatever the sizes of the machines: one of the same size or larger that ends leaves room the deploy
/// fits in, but GitHub hands that room to the next job of the ended machine's own scale set as the job ends, against
/// polls that still counted it (inferred, `docs/github-protocol.md`), before the deploy's scale set can show it. Only a
/// deploy already in line here, which goes first, takes it.
fn worth(settings: &Settings, status: &Status, size: Size) -> bool {
    !status.slots.is_empty()
        && (size.goes_ahead()
            || status
                .slots
                .iter()
                .all(|held| held.size.vm_bytes() < size.vm_bytes()))
        && theirs(settings, status, size)
}

/// Whether the memory one more machine of this size lacks is held, or still to be taken, by the Mac's own
/// machines: a Mac that would carry it without them is full, not short.
pub fn theirs(settings: &Settings, status: &Status, size: Size) -> bool {
    let without_machines = status
        .reading
        .map(|reading| reading.available_bytes.saturating_add(status.resident_bytes));
    without_machines
        // The machines kept for deploys stay kept when ours end: room made for a size only they keep out never comes.
        .is_some_and(|available| cf_budget::admit_alone(settings, &status.limits, available, size).is_ok())
}

#[cfg(test)]
mod tests {
    use cf_budget::{FakeHost, GIB, Host, HostFacts, Limits};

    use super::*;

    /// A headless host at 200% CPU overcommit with its memory free, four cores and four cf-4g machines: their vCPUs
    /// book all the host allows, so a deploy is refused for booked vCPUs.
    fn booked_full() -> (Budget, Now) {
        let settings = Settings::for_headless(
            HostFacts {
                total_bytes: 64 * GIB,
                cores: 4,
            },
            4,
        )
        .limited(&Limits {
            cpu_overcommit_percent: Some(200),
            ..Limits::default()
        })
        .expect("settings");
        assert!(settings.overcommits());
        let mut host = FakeHost::new(HostFacts {
            total_bytes: 64 * GIB,
            cores: 4,
        });
        host.set(|reading| reading.cpu_busy_percent = Some(0));
        let mut budget = Budget::new(settings).expect("budget");
        for _ in 0..4 {
            budget.adopt(Size::G4);
        }
        // The host is calm once the machines' starts are a minute behind it.
        for _ in 0..120 {
            host.pass(Millis::secs(1));
            budget.observe(host.now(), Some(host.read().expect("reading")));
        }
        let now = host.now();
        assert!(
            matches!(budget.fits(now, Size::Deploy4), Err(Refusal::Cpus { .. })),
            "{:?}",
            budget.fits(now, Size::Deploy4)
        );
        (budget, now)
    }

    // added: on a host that overcommits, only booked vCPUs earn a named deploy its place: busy cores, or machines that
    // wait for them, need not come back as our machines end. The budget never refuses a deploy for the wait
    // ([`cf_budget`] judges no deploy on it), so this asks the place directly.
    #[test]
    fn on_an_overcommitting_host_only_booked_vcpus_earn_a_named_deploy_its_place() {
        let (budget, now) = booked_full();
        let mut making = Making::default();
        making.name(Some(Size::Deploy4));
        for (why, place) in [
            (Refusal::Cpus { cap: 8, committed: 8 }, true),
            (
                Refusal::CpusBusy {
                    busy_percent: Some(100),
                },
                false,
            ),
            (Refusal::CpusBusy { busy_percent: None }, false),
            (
                Refusal::CpusWaiting {
                    wait: 9000,
                    limit_percent: 50,
                },
                false,
            ),
        ] {
            assert_eq!(
                making.place(&budget, now, Size::Deploy4, why, Reach::Pool),
                place,
                "{why:?}"
            );
        }
        // Not named, none of them does.
        let making = Making::default();
        assert!(!making.place(
            &budget,
            now,
            Size::Deploy4,
            Refusal::Cpus { cap: 8, committed: 8 },
            Reach::Pool
        ));
    }
}
