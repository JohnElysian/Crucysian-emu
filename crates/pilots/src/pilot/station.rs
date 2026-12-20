//! A station's guest list changes during selection, undocking and docking.
//! Only one of our pilots changes it at a time. Other stations and gates do
//! not wait for that pilot's reply.
use crate::wire::Client;
use anyhow::Result;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Priority {
    Routine,
    Dock,
    Urgent,
}
use Priority::*;

#[derive(Default)]
pub(crate) struct Stations {
    lanes: Mutex<HashMap<i64, Arc<Mutex<Lane>>>>,
}

#[derive(Default)]
struct Lane {
    next: u64,
    waiting: [VecDeque<u64>; 3],
    occupied: bool,
    last: Option<Instant>,
    arrivals: u8,
}

impl Lane {
    fn first(&self) -> Option<u64> {
        // Let a returning ship in ahead of the launch queue. Give routine
        // work a turn after three arrivals unless a pilot needs safety.
        let order = if self.arrivals >= 3 {
            [Urgent, Routine, Dock]
        } else {
            [Urgent, Dock, Routine]
        };
        order
            .into_iter()
            .find_map(|p| self.waiting[p as usize].front().copied())
    }
}

/// Owning the turn across the RPC also releases it on an error or disconnect.
pub(crate) struct Turn {
    lane: Arc<Mutex<Lane>>,
    station: i64,
    ticket: u64,
    priority: Priority,
    held: bool,
}
impl Stations {
    fn queue(&self, station: i64, priority: Priority) -> Turn {
        let lane = {
            let mut lanes = self.lanes.lock().unwrap();
            if lanes.len() >= 128 && !lanes.contains_key(&station) {
                // Every queued and active turn owns another reference.
                lanes.retain(|_, lane| Arc::strong_count(lane) > 1);
            }
            Arc::clone(lanes.entry(station).or_default())
        };
        let ticket = {
            let mut state = lane.lock().unwrap();
            state.next = state.next.wrapping_add(1);
            let ticket = state.next;
            state.waiting[priority as usize].push_back(ticket);
            ticket
        };
        Turn {
            lane,
            station,
            ticket,
            priority,
            held: false,
        }
    }

    /// A change of ship, session or owner instruction can cancel a queued
    /// move. A newly threatened ship can also move up to the urgent line.
    pub(crate) async fn wait(
        &self,
        station: i64,
        c: &mut Client,
        priority: impl Fn(&Client) -> Option<Priority>,
    ) -> Result<Option<Turn>> {
        let Some(mut current) = priority(c) else {
            return Ok(None);
        };
        let mut turn = self.queue(station, current);
        while let Some(delay) = turn.poll(current, Instant::now()) {
            // A long queue must not start an RPC timeout or abandon a
            // partially read notification. Finish each wait in full.
            c.wait(delay).await?;
            let Some(next) = priority(c) else {
                return Ok(None);
            };
            current = next;
        }
        Ok(Some(turn))
    }
}

impl Turn {
    pub(crate) fn station(&self) -> i64 {
        self.station
    }
    fn poll(&mut self, priority: Priority, now: Instant) -> Option<Duration> {
        let mut state = self.lane.lock().unwrap();
        if self.priority != priority {
            state.waiting[self.priority as usize].retain(|&t| t != self.ticket);
            state.waiting[priority as usize].push_back(self.ticket);
            self.priority = priority;
        }
        if state.occupied || state.first() != Some(self.ticket) {
            // Only the next few ships need to check frequently. Ships
            // outside keep a short interval in case of an attack or recall.
            let front = state.waiting[priority as usize]
                .iter()
                .take(4)
                .any(|&id| id == self.ticket);
            let millis = match (priority, front) {
                (Urgent, true) => 25,
                (Dock, true) => 70,
                (Routine, true) => 110,
                (Routine, false) => 375 + self.ticket % 90,
                (_, false) => 125 + self.ticket % 60,
            };
            return Some(Duration::from_millis(millis));
        }
        let spacing = match priority {
            Urgent => Duration::ZERO,
            Dock => Duration::from_millis(100),
            Routine => Duration::from_millis(250),
        };
        if let Some(last) = state.last {
            let elapsed = crucysian_domain::clock::game_elapsed(last, now).unwrap_or_default();
            let remaining = spacing.saturating_sub(elapsed);
            if !remaining.is_zero() {
                return Some(remaining);
            }
        }
        state.waiting[priority as usize].pop_front();
        state.occupied = true;
        state.arrivals = if priority == Routine {
            0
        } else {
            state.arrivals.saturating_add(1)
        };
        self.held = true;
        None
    }
}
impl Drop for Turn {
    fn drop(&mut self) {
        let mut state = self.lane.lock().unwrap();
        if self.held {
            state.occupied = false;
            state.last = Some(Instant::now());
        } else {
            state.waiting[self.priority as usize].retain(|&t| t != self.ticket);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_time(turn: &Turn) -> Instant {
        turn.lane.lock().unwrap().last.unwrap_or_else(Instant::now) + Duration::from_secs(1)
    }

    #[test]
    fn selection_blocks_its_own_station_through_the_followup_reply() {
        let stations = Stations::default();
        let mut select = stations.queue(11, Routine);
        let mut launch = stations.queue(11, Routine);
        let mut elsewhere = stations.queue(12, Routine);
        assert!(select.poll(Routine, Instant::now()).is_none());
        assert!(elsewhere.poll(Routine, Instant::now()).is_none());
        assert!(launch.poll(Routine, ready_time(&launch)).is_some());
        drop(select);
        let released = launch.lane.lock().unwrap().last.unwrap();
        assert_eq!(
            launch.poll(Routine, released),
            Some(Duration::from_millis(250))
        );
        assert!(
            launch
                .poll(Routine, released + Duration::from_millis(250))
                .is_none()
        );
    }

    #[test]
    fn a_deferred_departure_releases_its_turn_for_returning_ships() {
        let stations = Stations::default();
        let mut loading = stations.queue(11, Routine);
        assert!(loading.poll(Routine, Instant::now()).is_none());
        let mut dock = stations.queue(11, Dock);
        drop(loading);
        let mut returning = stations.queue(11, Urgent);
        let mut retry = stations.queue(11, Routine);
        assert!(returning.poll(Urgent, ready_time(&returning)).is_none());
        assert!(retry.poll(Routine, ready_time(&retry)).is_some());
        drop(returning);
        assert!(dock.poll(Dock, ready_time(&dock)).is_none());
        drop(dock);
        assert!(retry.poll(Routine, ready_time(&retry)).is_none());
    }

    #[test]
    fn imminent_danger_promotes_an_existing_docking_request_without_overlap() {
        let stations = Stations::default();
        let mut launch = stations.queue(11, Routine);
        assert!(launch.poll(Routine, Instant::now()).is_none());
        let mut dock = stations.queue(11, Dock);
        let mut endangered = stations.queue(11, Dock);
        assert!(endangered.poll(Urgent, ready_time(&endangered)).is_some());
        drop(launch);
        let released = endangered.lane.lock().unwrap().last.unwrap();
        assert!(dock.poll(Dock, ready_time(&dock)).is_some());
        assert!(endangered.poll(Urgent, released).is_none());
        assert!(dock.poll(Dock, ready_time(&dock)).is_some());
        drop(endangered);
        assert!(dock.poll(Dock, ready_time(&dock)).is_none());
    }

    #[test]
    fn abandoned_tickets_do_not_block_launches_and_ordinary_docks_take_turns() {
        let stations = Stations::default();
        let cancelled = stations.queue(1, Routine);
        let mut launch = stations.queue(1, Routine);
        let pause = stations.queue(1, Urgent);
        let mut docks: Vec<_> = (0..4).map(|_| stations.queue(1, Dock)).collect();
        drop(cancelled);
        drop(pause);
        let mut fourth = docks.pop().unwrap();
        for mut dock in docks {
            assert!(launch.poll(Routine, ready_time(&launch)).is_some());
            assert!(dock.poll(Dock, ready_time(&dock)).is_none());
        }
        assert!(fourth.poll(Dock, ready_time(&fourth)).is_some());
        assert!(launch.poll(Routine, ready_time(&launch)).is_none());
        drop(launch);
        assert!(fourth.poll(Dock, ready_time(&fourth)).is_none());
    }

    #[test]
    fn a_thousand_waiters_preserve_order_and_pruning_keeps_live_queues() {
        let stations = Stations::default();
        let mut line: Vec<_> = (0..1000).map(|_| stations.queue(9, Routine)).collect();
        for id in 100..2100 {
            drop(stations.queue(id, Routine));
        }
        assert!(stations.lanes.lock().unwrap().len() <= 128);
        let mut last = stations.queue(9, Routine);
        assert!(last.poll(Routine, ready_time(&last)).is_some());
        assert!(
            line.last_mut()
                .unwrap()
                .poll(Routine, Instant::now())
                .is_some()
        );
        for mut waiter in line {
            assert!(waiter.poll(Routine, ready_time(&waiter)).is_none());
            assert!(last.poll(Routine, ready_time(&last)).is_some());
        }
        assert!(last.poll(Routine, ready_time(&last)).is_none());
    }
}
