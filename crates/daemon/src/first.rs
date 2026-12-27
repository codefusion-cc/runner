//! Scale sets whose jobs go first: those that ask for a label of the Runner's `first_labels` (`cf-ops` and
//! `cf-gate` unless the settings say otherwise), short and light jobs such as the plan and apply of a host's
//! infrastructure, or the seconds a whole CI run waits for: the choice of its jobs and its verdict.
//!
//! On a host whose slots other repositories' jobs keep full, such a job waited behind them for hours (the Mac host,
//! 2026-11-30: one to three hours, every slot taken by jobs GitHub had assigned, which go first). Now its scale set
//! offers GitHub room through [`First`] while it has jobs queued, and each job that asks for such a label goes before
//! every other job in line and may take one machine of its size beyond the owner's counts
//! ([`cf_budget::Budget::fits_first`]), so it never waits for a slot behind the others. The memory the host keeps for
//! itself, its health and every hold still count, and nothing that runs is stopped for it. A host whose settings name
//! no such label sees no change.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use cf_budget::{Host, Size, Turn};

use crate::machines::Machines;
use crate::traits::{Capped, Claim, Reach, Refusal, SetKey, Slots, Ticket};
use crate::vms::Vms;

/// Whether a scale set or a job of these labels goes first: they name one of `first_labels`. GitHub's labels ignore
/// case.
pub fn goes_first(first_labels: &[String], labels: &[String]) -> bool {
    labels
        .iter()
        .any(|label| first_labels.iter().any(|first| first.eq_ignore_ascii_case(label)))
}

/// The machines' slots as a scale set whose jobs go first sees them: it promises and offers the room a job put first
/// has ([`Machines::first_offer`]). Which job is put first is the job's own labels' word ([`Turn::first`], set by the
/// scaler): GitHub may hand this scale set a job that asks for only some of its labels, and that one takes its turn
/// as any other.
pub struct First<H, V> {
    machines: Arc<Machines<H, V>>,
    /// The places in line of jobs not put first that GitHub handed this scale set. While one waits, its polls offer
    /// what any scale set's do: the room beyond the counts would draw more of them to a full host, each to wait here
    /// while another host could run it.
    plain: Mutex<BTreeSet<Ticket>>,
}

impl<H: Host + Send + 'static, V: Vms + 'static> First<H, V> {
    /// The slots of `machines` for one scale set whose jobs go first.
    pub fn new(machines: Arc<Machines<H, V>>) -> Self {
        Self {
            machines,
            plain: Mutex::new(BTreeSet::new()),
        }
    }

    fn plain(&self) -> std::sync::MutexGuard<'_, BTreeSet<Ticket>> {
        self.plain.lock().expect("plain")
    }
}

impl<H: Host + Send + 'static, V: Vms + 'static> Slots for First<H, V> {
    fn reserve(&self, size: Size) -> Result<Ticket, Refusal> {
        self.machines.reserve_with(size, None, true)
    }

    fn reserve_capped(&self, size: Size, kind: Capped) -> Result<Ticket, Refusal> {
        self.machines.reserve_with(size, Some(kind), true)
    }

    fn release(&self, ticket: Ticket) {
        self.machines.release(ticket);
    }

    fn claim_in_turn(&self, size: Size, promised: Option<Ticket>, turn: Turn) -> Claim {
        if turn.first {
            return self.machines.claim_turn(size, promised, turn);
        }
        // The promise may be room beyond the counts, which only a job put first takes: this one asks as any job.
        if let Some(ticket) = promised {
            self.machines.release(ticket);
        }
        let claim = self.machines.claim_in_turn(size, None, turn);
        if let Claim::Waits { ticket, .. } = &claim {
            self.plain().insert(*ticket);
        }
        claim
    }

    fn stands_for(&self, ticket: Ticket, job: Option<cf_console_client::JobRef>) {
        self.machines.stands_for(ticket, job);
    }

    fn set_turn(&self, ticket: Ticket, turn: Turn) {
        {
            let mut plain = self.plain();
            if turn.first {
                plain.remove(&ticket);
            } else if self.machines.waits(ticket) {
                plain.insert(ticket);
            }
        }
        self.machines.place_turn(ticket, turn);
    }

    fn ready(&self, ticket: Ticket) -> bool {
        self.machines.ready(ticket)
    }

    fn withdraw(&self, ticket: Ticket) {
        self.plain().remove(&ticket);
        self.machines.withdraw(ticket);
    }

    fn open_slots(&self, size: Size, reach: Reach) -> usize {
        self.machines.open_slots(size, reach)
    }

    fn offer_room(&self, set: &SetKey, size: Size, kind: Option<Capped>, reach: Reach) -> usize {
        let plain_waits = {
            let mut plain = self.plain();
            plain.retain(|&ticket| self.machines.waits(ticket));
            !plain.is_empty()
        };
        if plain_waits {
            self.machines.offer_room(set, size, kind, reach)
        } else {
            self.machines.first_offer(set, size, kind, reach)
        }
    }

    fn makes_room_again(&self, size: Size) -> bool {
        self.machines.makes_room_again(size)
    }

    fn withdraw_offer(&self, set: &SetKey) {
        self.machines.withdraw_offer(set);
    }

    fn offer_not_sent(&self, set: &SetKey) {
        self.machines.offer_not_sent(set);
    }

    fn state(&self) -> (bool, String) {
        self.machines.state()
    }

    fn held(&self) -> bool {
        self.machines.held()
    }

    fn mark_capped(&self, ticket: Ticket, kind: Capped) {
        self.machines.mark_capped(ticket, kind);
    }

    fn capped_room(&self, kind: Capped) -> usize {
        self.machines.capped_room(kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|label| (*label).to_string()).collect()
    }

    #[test]
    fn a_set_goes_first_when_it_asks_for_a_first_label_in_any_case() {
        let first = names(&["cf-ops"]);
        assert!(goes_first(&first, &names(&["cf-2g", "cf-ops"])));
        assert!(goes_first(&first, &names(&["CF-OPS", "cf-2g"])));
        assert!(!goes_first(&first, &names(&["cf-2g", "self-hosted"])));
        assert!(
            !goes_first(&first, &names(&["cf-2g", "cf-ops-old"])),
            "a longer label is another"
        );
        assert!(!goes_first(&first, &[]));
        assert!(
            !goes_first(&[], &names(&["cf-2g", "cf-ops"])),
            "none named: none goes first"
        );
    }
}
