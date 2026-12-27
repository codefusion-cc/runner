//! What the polls in flight offer GitHub, with several scale sets of one size that each ask at their own moment:
//! whatever order memory, slots and looks come in, the polls never offer more room than the Mac has, none goes on
//! offering a slot that is gone, and each scale set gets its turn at the room there is.

mod support;

use cf_daemon::Reach;
use std::collections::BTreeMap;
use std::time::Duration;

use cf_budget::{GIB, Size};
use cf_daemon::OFFER_STANDS;
use cf_daemon::testing::pass;
use cf_daemon::{Claim, Hosts, SetKey, Slots, Ticket};
use proptest::prelude::*;
use support::world::{REPO, SIZE, World};

/// One thing that happens. A number picks among what is there at that moment.
#[derive(Debug, Clone)]
enum Op {
    /// A listener's poll ends by itself and it asks again.
    Asks(u8),
    /// What else runs on the Mac leaves room for a machine, or for none.
    Memory(bool),
    /// A scaler promises GitHub a place.
    Promise,
    /// A promise or a machine's slot is given back.
    GiveBack(u8),
    /// GitHub assigns a job.
    Assign,
    /// A job that waits in line is cancelled.
    Withdraw(u8),
    /// The Mac is told to take no jobs, or to take them again.
    Pause(bool),
    /// Seconds pass, with a look each.
    Seconds(u8),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => any::<u8>().prop_map(Op::Asks),
        4 => any::<bool>().prop_map(Op::Memory),
        2 => Just(Op::Promise),
        2 => any::<u8>().prop_map(Op::GiveBack),
        2 => Just(Op::Assign),
        1 => any::<u8>().prop_map(Op::Withdraw),
        1 => any::<bool>().prop_map(Op::Pause),
        6 => (1u8..4).prop_map(Op::Seconds),
    ]
}

/// The listeners of one size, one per scale set, each with what its poll in flight offers: room for one more, or
/// none.
struct Listeners {
    offers: [bool; 4],
    rung: usize,
}

impl Listeners {
    fn new(w: &World) -> Listeners {
        let mut listeners = Listeners {
            offers: [false; 4],
            rung: w.nudges(),
        };
        listeners.all_ask(w);
        listeners
    }

    fn ask(&mut self, w: &World, i: usize) {
        self.offers[i] = w.m.offer_room(&set(i), SIZE, None, Reach::Alone) > 0;
    }

    fn all_ask(&mut self, w: &World) {
        for i in 0..self.offers.len() {
            self.ask(w, i);
        }
    }

    fn offering(&self) -> usize {
        self.offers.iter().filter(|&&offers| offers).count()
    }

    /// A bell that rang ends every poll: each listener asks again.
    fn hear(&mut self, w: &World) {
        let rung = w.nudges();
        if rung != self.rung {
            self.rung = rung;
            self.all_ask(w);
        }
    }
}

fn set(i: usize) -> SetKey {
    (REPO.to_string(), 100 + i64::try_from(i).expect("few"))
}

fn free(w: &World) -> usize {
    w.m.snapshot().room(SIZE).free.map_or(0, |free| free as usize)
}

fn take<T>(from: &mut Vec<T>, i: u8) -> Option<T> {
    (!from.is_empty()).then(|| from.remove(usize::from(i) % from.len()))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn no_poll_goes_on_offering_what_the_mac_no_longer_has(ops in prop::collection::vec(op(), 0..40)) {
        let w = World::new(2);
        let mut listeners = Listeners::new(&w);
        let mut held: Vec<Ticket> = Vec::new();
        let mut waiting: Vec<Ticket> = Vec::new();
        for op in ops {
            match op {
                Op::Asks(i) => {
                    let i = usize::from(i) % listeners.offers.len();
                    listeners.ask(&w, i);
                }
                Op::Memory(room) => {
                    let bytes = if room { 64 * GIB } else { w.parts.settings.away.floor_bytes + GIB };
                    w.m.with_host(|host| host.set(|r| r.available_bytes = bytes));
                }
                Op::Promise => held.extend(w.m.reserve(SIZE)),
                Op::GiveBack(i) => {
                    if let Some(ticket) = take(&mut held, i) {
                        w.m.release(ticket);
                    }
                }
                Op::Assign => match w.m.claim(SIZE, None) {
                    Claim::Start(ticket) => held.push(ticket),
                    Claim::Waits { ticket, .. } => waiting.push(ticket),
                    Claim::Never(why) => panic!("the size is one the Mac runs: {why}"),
                },
                Op::Withdraw(i) => {
                    if let Some(ticket) = take(&mut waiting, i) {
                        w.m.withdraw(ticket);
                    }
                }
                Op::Pause(paused) => w.m.pause(paused),
                Op::Seconds(seconds) => {
                    for _ in 0..seconds {
                        pass(&w.m, 1);
                        listeners.hear(&w);
                    }
                }
            }
            listeners.hear(&w);
        }
        // A look tells the listeners every five seconds at most: after six, each has heard what is true.
        for _ in 0..6 {
            pass(&w.m, 1);
            listeners.hear(&w);
        }
        // Then they keep asking, the Mac left as it is: the polls never offer more room than it has, and while it
        // has some, each scale set gets its turn.
        // Every poll in flight has ended and asked again by then: none stands longer than `OFFER_STANDS`.
        listeners.all_ask(&w);
        listeners.hear(&w);
        let room = free(&w).min(listeners.offers.len());
        let mut offered = [false; 4];
        // A turn is two polls and the one that gives the room up: four scale sets have had theirs in sixteen.
        for _ in 0..16 {
            for (i, got) in offered.iter_mut().enumerate() {
                listeners.ask(&w, i);
                prop_assert!(listeners.offering() <= room, "{} polls offer room for {}", listeners.offering(), room);
                *got |= listeners.offers[i];
            }
            listeners.hear(&w);
            prop_assert!(listeners.offering() <= room, "{} polls offer room for {}", listeners.offering(), room);
        }
        prop_assert_eq!(offered, [room > 0; 4]);
    }
}

/// The Mac with room for one more machine: the other runs a job.
fn one_free() -> World {
    let w = World::new(2);
    assert!(matches!(w.m.claim(SIZE, None), Claim::Start(_)));
    assert_eq!(free(&w), 1);
    w
}

#[test]
fn scale_sets_share_the_room_their_polls_offer() {
    let w = one_free();
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 1);
    assert_eq!(
        w.m.offer_room(&set(1), SIZE, None, Reach::Alone),
        0,
        "the one free machine is offered by the first poll already"
    );
    assert_eq!(w.m.offer_room(&set(2), SIZE, None, Reach::Alone), 0);
    assert_eq!(
        w.m.offer_room(&set(0), SIZE, None, Reach::Alone),
        1,
        "a poll that asks again offers what its last one did"
    );
}

#[test]
fn room_a_poll_offered_is_offered_again_once_its_job_starts_or_the_room_goes() {
    let w = one_free();
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 1);
    // GitHub assigns the job: the machine is full, and no poll offers anything.
    let Claim::Start(job) = w.m.claim(SIZE, None) else {
        panic!("the offered room was there");
    };
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 0);
    assert_eq!(w.m.offer_room(&set(1), SIZE, None, Reach::Alone), 0);
    // It ends: the next poll to ask gets the room.
    w.m.release(job);
    assert_eq!(w.m.offer_room(&set(1), SIZE, None, Reach::Alone), 1);
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 0);
}

#[test]
fn a_size_offered_counts_against_every_other_size() {
    // Room for two machines of the size, or one twice as large.
    let w = World::new(2);
    assert_eq!(Size::G4.vm_bytes(), 2 * SIZE.vm_bytes());
    assert_eq!(w.m.offer_room(&set(0), Size::G4, None, Reach::Alone), 1);
    assert_eq!(
        w.m.offer_room(&set(1), SIZE, None, Reach::Alone),
        0,
        "the large machine offered takes the room of two"
    );
}

#[test]
fn a_scale_set_with_jobs_queued_goes_before_those_without() {
    let w = one_free();
    w.m.set_demand(BTreeMap::from([(set(0), false), (set(1), true), (set(2), false)]));
    assert_eq!(
        w.m.offer_room(&set(0), SIZE, None, Reach::Alone),
        1,
        "with no other poll offering, one without jobs offers too"
    );
    assert_eq!(
        w.m.offer_room(&set(1), SIZE, None, Reach::Alone),
        1,
        "one with jobs queued is not kept out by it"
    );
    assert_eq!(
        w.m.offer_room(&set(2), SIZE, None, Reach::Alone),
        0,
        "one without jobs is kept out by both"
    );
    assert_eq!(
        w.m.offer_room(&set(3), SIZE, None, Reach::Alone),
        0,
        "nor does one whose queue was not read get past them"
    );
}

#[test]
fn scale_sets_of_two_repositories_with_the_same_number_are_two() {
    // GitHub numbers each repository's scale sets from its own start: on one host, a busy repository's set and an idle
    // one's can both be 15.
    let w = one_free();
    let busy = ("codefusion-cc/busy".to_string(), 15);
    let idle = ("codefusion-cc/idle".to_string(), 15);
    w.m.set_demand(BTreeMap::from([(busy.clone(), true), (idle.clone(), false)]));
    assert_eq!(w.m.offer_room(&busy, SIZE, None, Reach::Alone), 1);
    assert_eq!(
        w.m.offer_room(&idle, SIZE, None, Reach::Alone),
        0,
        "the other repository's poll neither ends the offer nor gets the room"
    );
    assert_eq!(
        w.m.offer_room(&busy, SIZE, None, Reach::Alone),
        1,
        "the busy set's second poll offers the room again, so GitHub sees it twice"
    );
    w.m.withdraw_offer(&idle);
    assert_eq!(
        w.m.offer_room(&busy, SIZE, None, Reach::Alone),
        1,
        "nor does the other one's withdrawal take the room from it"
    );
}

#[test]
fn an_offer_github_never_fills_stands_no_longer_than_a_poll() {
    let w = one_free();
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 1);
    // Its listener asks no more: it stopped, or lost its session. The Mac's own clock may race meanwhile.
    pass(&w.m, 600);
    w.clock.advance(OFFER_STANDS - Duration::from_secs(1));
    assert_eq!(
        w.m.offer_room(&set(1), SIZE, None, Reach::Alone),
        0,
        "the first poll may still be in flight"
    );
    w.clock.advance(Duration::from_secs(1));
    assert_eq!(
        w.m.offer_room(&set(1), SIZE, None, Reach::Alone),
        1,
        "it has ended by now, and its room is offered again"
    );
}

/// A Google Compute Engine host of the CI pool: 15.6 GB and 8 CPUs, given to CI.
fn gcp() -> World {
    World::on(cf_budget::Settings::for_headless(
        cf_budget::HostFacts {
            total_bytes: 15_600 * 1024 * 1024,
            cores: 8,
        },
        8,
    ))
}

#[test]
fn a_machine_with_room_still_fills_every_slot_and_a_full_one_takes_nothing() {
    let w = gcp();
    let room = free_of(&w, Size::G4);
    assert_eq!(room, 3, "the pool's hosts run three cf-4g at once");
    // Every scale set asks: as many offer as there are slots, however many sets there are.
    let offered = (0..8)
        .filter(|&i| w.m.offer_room(&set(i), Size::G4, None, Reach::Alone) > 0)
        .count();
    assert_eq!(offered, 3);
    // Two of the jobs come: the third slot is still offered, by one poll.
    for _ in 0..2 {
        assert!(matches!(w.m.claim(Size::G4, None), Claim::Start(_)));
    }
    let offered = (0..8)
        .filter(|&i| w.m.offer_room(&set(i), Size::G4, None, Reach::Alone) > 0)
        .count();
    assert_eq!(offered, 1);
    // What else runs takes the memory: no poll offers anything, and no job is acquired.
    let floor = w.parts.settings.away.floor_bytes;
    w.m.with_host(|host| host.set(|r| r.available_bytes = floor + GIB));
    pass(&w.m, 1);
    let offered = (0..8)
        .filter(|&i| w.m.offer_room(&set(i), Size::G4, None, Reach::Alone) > 0)
        .count();
    assert_eq!(offered, 0);
    assert!(w.m.reserve(Size::G4).is_err(), "a full machine acquires no job");
}

/// Deploy sets' capacity is offered first: a deploy set's poll with a deploy queued takes the one free machine from
/// the cf-2g poll in flight, whose listener the bell makes ask again, and no cf-2g set gets it while the deploy's
/// offer stands, beyond the two polls of a turn too.
#[test]
fn a_deploy_sets_poll_takes_the_room_from_the_polls_of_other_sizes_in_flight() {
    let w = one_free();
    assert_eq!(
        w.m.offer_room(&set(0), SIZE, None, Reach::Alone),
        1,
        "alone, a cf-2g poll offers the room"
    );
    w.m.set_demand(BTreeMap::from([(set(1), true)]));
    let rung = w.nudges();
    assert_eq!(
        w.m.offer_room(&set(1), Size::Deploy2, None, Reach::Alone),
        1,
        "the deploy set's poll is offered the room all the same"
    );
    assert_eq!(w.nudges(), rung + 1, "and the cf-2g poll in flight ends");
    assert_eq!(
        w.m.offer_room(&set(0), SIZE, None, Reach::Alone),
        0,
        "asked again, it offers none"
    );
    assert_eq!(
        w.m.offer_room(&set(2), SIZE, None, Reach::Alone),
        0,
        "nor does another cf-2g set"
    );
    for poll in 0..4 {
        assert_eq!(
            w.m.offer_room(&set(1), Size::Deploy2, None, Reach::Alone),
            1,
            "the deploy's poll {poll}"
        );
        assert_eq!(
            w.m.offer_room(&set(0), SIZE, None, Reach::Alone),
            0,
            "beside the deploy's poll {poll}"
        );
        assert_eq!(
            w.m.offer_room(&set(2), SIZE, None, Reach::Alone),
            0,
            "beside the deploy's poll {poll}"
        );
    }
    // The deploy set stops offering: a cf-2g set gets the room at once.
    w.m.withdraw_offer(&set(1));
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 1);
}

/// An idle deploy set, or one whose queue nobody could read, takes its turn as any set does: on a full host it would
/// otherwise keep every other size out. Once a deploy is queued, its poll asks again at once and takes the room.
#[test]
fn a_deploy_set_with_no_deploy_known_queued_takes_no_room_from_the_others() {
    let w = one_free();
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 1);
    let rung = w.nudges();
    assert_eq!(
        w.m.offer_room(&set(1), Size::Deploy2, None, Reach::Alone),
        0,
        "its queue is unread"
    );
    w.m.set_demand(BTreeMap::from([(set(1), false)]));
    assert_eq!(
        w.m.offer_room(&set(1), Size::Deploy2, None, Reach::Alone),
        0,
        "nothing queued"
    );
    assert_eq!(w.nudges(), rung, "no poll of another size ends");
    assert_eq!(
        w.m.offer_room(&set(0), SIZE, None, Reach::Alone),
        1,
        "the cf-2g set keeps its room"
    );

    w.m.set_demand(BTreeMap::from([(set(1), true)]));
    assert_eq!(w.nudges(), rung + 1, "the deploy set's poll asks again");
    assert_eq!(w.m.offer_room(&set(1), Size::Deploy2, None, Reach::Alone), 1);
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 0);
}

/// An idle deploy set that polled first costs no other set its room: on a host with room for one machine and no
/// reserve, a cf-2g job queued now finds its set offering it, without waiting for the next read of the queue.
#[test]
fn an_idle_deploy_sets_offer_costs_another_set_no_room() {
    let w = one_free();
    w.m.set_demand(BTreeMap::from([(set(0), false), (set(1), false)]));
    assert_eq!(
        w.m.offer_room(&set(1), Size::Deploy2, None, Reach::Alone),
        1,
        "alone, it offers the room"
    );
    assert_eq!(
        w.m.offer_room(&set(0), SIZE, None, Reach::Alone),
        1,
        "the cf-2g set offers it as well"
    );
    // Unread, an idle deploy set is no cost either.
    let w = one_free();
    assert_eq!(w.m.offer_room(&set(1), Size::Deploy2, None, Reach::Alone), 1);
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 1);
    assert_eq!(
        w.m.offer_room(&set(2), SIZE, None, Reach::Alone),
        0,
        "a second cf-2g set still waits behind the first"
    );
}

/// A deploy's poll that fits beside the other polls in flight ends none of them, and a cf-2g set asked first keeps
/// its offer beside a deploy set's while the host has room for both.
#[test]
fn a_deploy_sets_poll_with_room_beside_the_others_rings_no_bell() {
    let w = World::new(2);
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 1);
    let rung = w.nudges();
    assert_eq!(w.m.offer_room(&set(1), Size::Deploy2, None, Reach::Alone), 1);
    assert_eq!(w.nudges(), rung, "room for both: no poll ends");
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 1);
    assert_eq!(
        w.m.offer_room(&set(2), SIZE, None, Reach::Alone),
        1,
        "the idle deploy set's offer costs it nothing"
    );
    w.m.set_demand(BTreeMap::from([(set(1), true)]));
    assert_eq!(w.m.offer_room(&set(1), Size::Deploy2, None, Reach::Alone), 1);
    assert_eq!(
        w.m.offer_room(&set(2), SIZE, None, Reach::Alone),
        0,
        "with a deploy queued, the two machines are offered"
    );
}

fn free_of(w: &World, size: Size) -> usize {
    w.m.snapshot().room(size).free.map_or(0, |free| free as usize)
}

#[test]
fn jobs_queued_for_a_scale_set_end_the_polls_of_those_without() {
    let w = one_free();
    w.m.set_demand(BTreeMap::from([(set(0), false), (set(1), false)]));
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 1);
    let rung = w.nudges();
    w.m.set_demand(BTreeMap::from([(set(0), false), (set(1), false)]));
    assert_eq!(w.nudges(), rung, "nothing new is queued");
    w.m.set_demand(BTreeMap::from([(set(0), false), (set(1), true)]));
    assert_eq!(w.nudges(), rung + 1, "the polls ask again");
    assert_eq!(w.m.offer_room(&set(1), SIZE, None, Reach::Alone), 1);
}

#[test]
fn a_scale_set_that_stops_offering_gives_its_room_back_at_once() {
    let w = one_free();
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 1);
    assert_eq!(w.m.offer_room(&set(1), SIZE, None, Reach::Alone), 0);
    // Its job waited too long, or its listener went away: it offers nothing from now on.
    w.m.withdraw_offer(&set(0));
    assert_eq!(
        w.m.offer_room(&set(1), SIZE, None, Reach::Alone),
        1,
        "not a minute later"
    );
}

#[test]
fn room_offered_by_no_poll_that_reached_github_does_not_use_up_the_turn() {
    let w = one_free();
    // The first set's turn: two polls that offer the room; the second set, passed over, waits for it.
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 1);
    assert_eq!(w.m.offer_room(&set(1), SIZE, None, Reach::Alone), 0);
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 1);
    assert_eq!(
        w.m.offer_room(&set(0), SIZE, None, Reach::Alone),
        0,
        "the first set's turn is over"
    );
    // The second set's turn starts with a number a nudge replaced before any poll carried it.
    assert_eq!(w.m.offer_room(&set(1), SIZE, None, Reach::Alone), 1);
    w.m.offer_not_sent(&set(1));
    assert_eq!(w.m.offer_room(&set(1), SIZE, None, Reach::Alone), 1);
    assert_eq!(w.m.offer_room(&set(0), SIZE, None, Reach::Alone), 0);
    assert_eq!(
        w.m.offer_room(&set(1), SIZE, None, Reach::Alone),
        1,
        "GitHub saw one poll offer the room: the second is the set's too, or GitHub never assigns it"
    );
}

/// Two simulated hours on a host with room for one machine at a time, and what comes in them. Every scale set of
/// `sizes` has jobs queued all along and polls every 5 seconds, in this order and the other way round in turn. GitHub
/// hands a set a job once its last two polls both offered room, unless it holds the set's jobs (`held`); a job runs a
/// minute. `each_round` is called before the polls of each round with its second. How many jobs of each set started,
/// and the longest time between two starts.
fn two_hours_of(sizes: &[Size], held: &[usize], each_round: impl Fn(&World, u64)) -> (Vec<usize>, u64) {
    let mut w = one_free();
    w.m.set_demand((0..sizes.len()).map(|i| (set(i), true)).collect());
    let mut polls = vec![(0, 0); sizes.len()];
    let mut starts = vec![0; sizes.len()];
    let mut running: Option<(u64, Ticket)> = None;
    let (mut last, mut longest) = (0, 0);
    for round in 0..7200 / 5 {
        let at = round * 5;
        if let Some((_, ticket)) = running.take_if(|(end, _)| *end <= at) {
            w.m.release(ticket);
        }
        each_round(&w, at);
        let mut order: Vec<usize> = (0..sizes.len()).collect();
        if round % 2 == 1 {
            order.reverse();
        }
        for i in order {
            polls[i] = (w.m.offer_room(&set(i), sizes[i], None, Reach::Pool), polls[i].0);
        }
        let handed = (0..sizes.len()).find(|i| !held.contains(i) && polls[*i].0.min(polls[*i].1) > 0);
        if let Some(i) = handed {
            let Claim::Start(ticket) = w.m.claim(sizes[i], None) else {
                panic!("a poll offered room for it");
            };
            let runner = w.name();
            w.m.registering(&runner, &set(i).0, set(i).1);
            running = Some((at + 60, ticket));
            polls[i] = (0, 0);
            starts[i] += 1;
            longest = longest.max(at - last);
            last = at;
        }
        pass(&w.m, 5);
    }
    (starts, longest.max(7200 - last))
}

/// GitHub may hold a queued deploy back from a set that offers it room, for hours. The host's room then goes to the
/// others after two minutes, for ten: also with three such sets, which share the two minutes.
#[test]
fn a_deploy_github_holds_back_leaves_the_room_to_the_others_after_two_minutes() {
    for deploys in [1, 3] {
        let mut sizes = vec![Size::Deploy2; deploys];
        sizes.push(SIZE);
        let held: Vec<usize> = (0..deploys).collect();
        let (starts, longest) = two_hours_of(&sizes, &held, |_, _| {});
        println!("{deploys} held: {starts:?}, {longest} s");
        assert!(starts[deploys] >= 85, "{deploys} held: {starts:?}");
        assert!(longest <= 60 + 120 + 15, "{deploys} held: {longest} s");
    }
}

/// Held deploys whose queues change every minute share the room with the others at worst: an ordinary set has it for
/// half the time.
#[test]
fn held_deploys_queued_anew_every_minute_leave_the_others_half_the_time() {
    let sizes = [Size::Deploy2, Size::Deploy2, Size::Deploy2, SIZE];
    let (starts, longest) = two_hours_of(&sizes, &[0, 1, 2], |w, at| {
        if at % 60 == 0 {
            let newest = i64::try_from(at).expect("seconds");
            let queues = (0..4).map(|i| (set(i), Some((if i == 3 { 0 } else { newest }, 0))));
            w.m.set_queues(queues.collect());
        }
    });
    println!("{starts:?}, {longest} s");
    assert!(
        starts[3] >= 45 && longest <= 60 + 120 + 15,
        "{starts:?}, {longest} s"
    );
}

/// Deploys that do come stay first, all of them, beside a held set too.
#[test]
fn deploys_that_come_go_first_all_along_beside_a_held_one() {
    let (starts, longest) = two_hours_of(&[Size::Deploy2, Size::Deploy2, SIZE], &[1], |_, _| {});
    println!("{starts:?}, {longest} s");
    assert!(starts[0] >= 100 && starts[2] == 0, "{starts:?}");
}

/// A held deploy set goes first again once a newer job is queued for it, and its poll asks again for that; a queue read
/// again as it was changes nothing.
#[test]
fn a_newer_deploy_or_merge_job_queued_lets_its_set_go_first_again() {
    for size in [Size::Deploy2, Size::Merge2] {
        let (deploy, other) = (set(0), set(1));
        let w = one_free();
        let queues = |newest: i64| {
            w.m.set_queues(BTreeMap::from([
                (deploy.clone(), Some((newest, 1))),
                (other.clone(), Some((1, 1))),
            ]));
        };
        let polls = || {
            let first = w.m.offer_room(&deploy, size, None, Reach::Pool);
            (first, w.m.offer_room(&other, SIZE, None, Reach::Pool))
        };
        queues(1);
        for at in 0..24 {
            assert_eq!(polls(), (1, 0), "{} s", at * 5);
            pass(&w.m, 5);
        }
        assert_eq!(w.m.offer_room(&other, SIZE, None, Reach::Pool), 1, "120 s");
        assert_eq!(polls(), (0, 1));
        pass(&w.m, 125);
        let rung = w.nudges();
        queues(1);
        assert_eq!(polls(), (0, 1), "the same jobs");
        assert_eq!(w.nudges(), rung);
        queues(2);
        assert_eq!(w.nudges(), rung + 1, "the polls ask again");
        assert_eq!(polls(), (1, 0), "a newer one");
    }
}

/// The seconds after a deploy or a merge set's listener withdrew its poll are none of its two minutes.
#[test]
fn a_withdrawn_deploy_or_merge_poll_uses_up_none_of_its_two_minutes() {
    for size in [Size::Deploy2, Size::Merge2] {
        let (deploy, other) = (set(0), set(1));
        let w = one_free();
        w.m.set_demand(BTreeMap::from([(deploy.clone(), true), (other.clone(), true)]));
        for round in 0..10 {
            assert_eq!(
                w.m.offer_room(&deploy, size, None, Reach::Pool),
                1,
                "round {round}"
            );
            assert_eq!(
                w.m.offer_room(&other, SIZE, None, Reach::Pool),
                0,
                "round {round}"
            );
            pass(&w.m, 5);
            w.m.withdraw_offer(&deploy);
            pass(&w.m, 95);
        }
    }
}

/// A deploy set whose jobs go first too (`[cf-deploy, cf-gate]`) takes no other set's room: held or not, the others
/// offer all there is.
#[test]
fn a_held_deploy_set_put_first_takes_no_room_from_the_others() {
    let w = one_free();
    let first = cf_daemon::first::First::new(w.m.clone());
    w.m.set_demand(BTreeMap::from([(set(0), true), (set(1), true)]));
    for poll in 0..100 {
        assert_eq!(
            first.offer_room(&set(0), Size::Deploy2, None, Reach::Pool),
            1,
            "poll {poll}"
        );
        assert_eq!(w.m.offer_room(&set(1), SIZE, None, Reach::Pool), 1, "poll {poll}");
        pass(&w.m, 5);
    }
}

/// A held deploy set that goes before nobody still offers the room no other set wants, so GitHub can hand its deploy
/// over at any look.
#[test]
fn a_held_deploy_set_alone_offers_the_room_all_along() {
    let w = one_free();
    w.m.set_demand(BTreeMap::from([(set(0), true), (set(1), false)]));
    for poll in 0..200 {
        assert_eq!(
            w.m.offer_room(&set(0), Size::Deploy2, None, Reach::Pool),
            1,
            "poll {poll}"
        );
        pass(&w.m, 5);
    }
}

/// A merge set's capacity is offered before every ordinary set's and after a deploy set's, once a job is known queued.
#[test]
fn a_merge_sets_poll_goes_before_ordinary_polls_and_after_a_deploys() {
    let (ordinary, merge, deploy) = (set(0), set(1), set(2));
    let w = one_free();
    assert_eq!(w.m.offer_room(&ordinary, SIZE, None, Reach::Pool), 1);
    // Its queue unread, or empty: it takes its turn, and an ordinary set keeps the room.
    assert_eq!(w.m.offer_room(&merge, Size::Merge2, None, Reach::Pool), 0);
    w.m.set_demand(BTreeMap::from([(merge.clone(), false)]));
    assert_eq!(w.m.offer_room(&merge, Size::Merge2, None, Reach::Pool), 0);
    assert_eq!(w.m.offer_room(&ordinary, SIZE, None, Reach::Pool), 1);

    let rung = w.nudges();
    w.m.set_demand(BTreeMap::from([(merge.clone(), true), (ordinary.clone(), true)]));
    assert_eq!(w.nudges(), rung + 1, "its poll asks again");
    for poll in 0..4 {
        assert_eq!(
            w.m.offer_room(&merge, Size::Merge2, None, Reach::Pool),
            1,
            "poll {poll}"
        );
        assert_eq!(
            w.m.offer_room(&ordinary, SIZE, None, Reach::Pool),
            0,
            "poll {poll}"
        );
    }

    // A deploy queued beside it goes first, and the merge set gives way.
    w.m.set_demand(BTreeMap::from([
        (merge.clone(), true),
        (deploy.clone(), true),
        (ordinary.clone(), true),
    ]));
    assert_eq!(w.m.offer_room(&deploy, Size::Deploy2, None, Reach::Pool), 1);
    assert_eq!(w.m.offer_room(&merge, Size::Merge2, None, Reach::Pool), 0);
    assert_eq!(w.m.offer_room(&ordinary, SIZE, None, Reach::Pool), 0);
    assert_eq!(w.m.offer_room(&deploy, Size::Deploy2, None, Reach::Pool), 1);
    // The deploy handed out, the merge set is next.
    w.m.withdraw_offer(&deploy);
    w.m.set_demand(BTreeMap::from([(merge.clone(), true), (ordinary.clone(), true)]));
    assert_eq!(w.m.offer_room(&merge, Size::Merge2, None, Reach::Pool), 1);
    assert_eq!(w.m.offer_room(&ordinary, SIZE, None, Reach::Pool), 0);
}

/// GitHub holds a merge job back for good: ordinary jobs work on as beside a held deploy, and deploys that come lose
/// nothing by it.
#[test]
fn a_held_merge_set_gives_way_to_ordinary_jobs_and_costs_deploys_nothing() {
    let (starts, longest) = two_hours_of(&[Size::Merge2, SIZE], &[0], |_, _| {});
    println!("held merge, ordinary: {starts:?}, longest without a start {longest} s");
    assert_eq!(starts[0], 0);
    assert!(starts[1] >= 90 && longest <= 190, "{starts:?} {longest}");
    let (alone, _) = two_hours_of(&[Size::Deploy2, SIZE], &[], |_, _| {});
    let (beside, _) = two_hours_of(&[Size::Deploy2, SIZE, Size::Merge2], &[2], |_, _| {});
    println!("deploys, ordinary: {alone:?}, beside a held merge {beside:?}");
    assert_eq!(beside[..2], alone);
}

/// One lane: a held deploy and held merge sets take the two minutes together, not one after the other.
#[test]
fn a_held_deploy_and_held_merge_sets_share_the_two_minutes() {
    let sizes = [Size::Deploy2, Size::Merge2, Size::Merge2, SIZE];
    let (starts, longest) = two_hours_of(&sizes, &[0, 1, 2], |_, _| {});
    println!("three held, ordinary: {starts:?}, longest without a start {longest} s");
    assert!(starts[3] >= 90 && longest <= 190, "{starts:?} {longest}");
}

/// Merge jobs that keep coming have the room for as long as they do, but for the deploys, which go first.
#[test]
fn merge_jobs_that_come_go_first_all_along_behind_deploys() {
    let (starts, _) = two_hours_of(&[SIZE, Size::Merge2], &[], |_, _| {});
    assert!(starts[0] == 0 && starts[1] > 100, "{starts:?}");
    let (starts, _) = two_hours_of(&[Size::Merge2, Size::Deploy2], &[], |_, _| {});
    assert!(starts[0] == 0 && starts[1] > 100, "{starts:?}");
}

/// While the merge sets give way, a deploy just queued goes first at once.
#[test]
fn a_deploy_queued_while_a_held_merge_set_gives_way_goes_first() {
    let (merge, other, deploy) = (set(0), set(1), set(2));
    let w = one_free();
    let demand = |deploys: bool| {
        w.m.set_demand(BTreeMap::from([
            (merge.clone(), true),
            (other.clone(), true),
            (deploy.clone(), deploys),
        ]));
    };
    demand(false);
    for at in 0..24 {
        assert_eq!(w.m.offer_room(&merge, Size::Merge2, None, Reach::Pool), 1, "{at}");
        assert_eq!(w.m.offer_room(&other, SIZE, None, Reach::Pool), 0, "{at}");
        pass(&w.m, 5);
    }
    assert_eq!(w.m.offer_room(&other, SIZE, None, Reach::Pool), 1, "120 s");
    assert_eq!(w.m.offer_room(&merge, Size::Merge2, None, Reach::Pool), 0);
    demand(true);
    assert_eq!(w.m.offer_room(&deploy, Size::Deploy2, None, Reach::Pool), 1);
    assert_eq!(w.m.offer_room(&other, SIZE, None, Reach::Pool), 0);
}

/// A merge set served anew as an ordinary one, its repository made public, goes before nobody.
#[test]
fn a_merge_set_that_became_ordinary_goes_first_no_more() {
    let w = one_free();
    w.m.set_demand(BTreeMap::from([(set(0), true), (set(1), true)]));
    assert_eq!(w.m.offer_room(&set(0), Size::Merge2, None, Reach::Pool), 1);
    w.m.withdraw_offer(&set(0));
    assert_eq!(w.m.offer_room(&set(1), SIZE, None, Reach::Pool), 1);
    assert_eq!(w.m.offer_room(&set(0), Size::G2, None, Reach::Pool), 0);
    assert_eq!(
        w.m.offer_room(&set(1), SIZE, None, Reach::Pool),
        1,
        "it keeps its room"
    );
}

/// Three deploys 20 minutes apart are each offered here for 35 seconds and go to another host. The fourth, which stays
/// queued, has its two minutes whole.
#[test]
fn deploys_other_hosts_took_leave_a_later_one_its_two_minutes() {
    let (deploy, other) = (set(0), set(1));
    let w = one_free();
    let queues = |newest: Option<i64>| {
        w.m.set_queues(BTreeMap::from([
            (deploy.clone(), newest.map(|at| (at, 1))),
            (other.clone(), Some((1, 1))),
        ]));
    };
    let polls = || {
        let first = w.m.offer_room(&deploy, Size::Deploy2, None, Reach::Pool);
        (first, w.m.offer_room(&other, SIZE, None, Reach::Pool))
    };
    for k in 1..=3 {
        queues(Some(k));
        for _ in 0..7 {
            assert_eq!(polls(), (1, 0), "deploy {k}");
            pass(&w.m, 5);
        }
        queues(None);
        for _ in 0..233 {
            polls();
            pass(&w.m, 5);
        }
    }
    queues(Some(4));
    for at in 0..24 {
        assert_eq!(polls(), (1, 0), "{} s", at * 5);
        pass(&w.m, 5);
    }
    assert_eq!(w.m.offer_room(&other, SIZE, None, Reach::Pool), 1, "120 s");
}
