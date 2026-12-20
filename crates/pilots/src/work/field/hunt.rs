//! Choose among contacts actually visible at this belt. Full approach
//! checks scan nearby ships, so bound the number of alternatives per visit.
use super::*;
use crate::catalog::Kind;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Prospect {
    cover: u8,
    approach: u32,
    effort: u64,
    distance: u32,
    id: i64,
}
impl Prospect {
    fn new(id: i64, k: &Kind, distance: f64, reach: f64, rookie: bool, saving: bool) -> Self {
        // Prefer an attainable target before optimizing earnings. Within
        // the same 10 km approach band a pilot saving for equipment prefers
        // more bounty per point of health. A distant premium must not
        // pull the pilot across a whole belt past a nearer paying target.
        let beyond = (distance - reach).max(0.);
        let effort = if saving && k.bounty.is_finite() && k.bounty > 0. {
            k.hit_points * 1_000_000. / k.bounty
        } else {
            k.hit_points * 1_000_000.
        };
        Self {
            cover: if rookie { wing::required_cover(k) } else { 0 },
            approach: (beyond / 10_000.).ceil() as u32,
            effort: effort as u64,
            distance: distance as u32,
            id,
        }
    }
}

#[derive(Default)]
struct Options([Option<Prospect>; 4]);
impl Options {
    fn consider(&mut self, mut candidate: Prospect) {
        for current in &mut self.0 {
            if current.is_some_and(|p| p <= candidate) {
                continue;
            }
            let Some(previous) = current.replace(candidate) else {
                break;
            };
            candidate = previous;
        }
    }
    // Try all live commitments before requesting another pilot. A request
    // changes only the rendezvous. risk() still has to approve every move.
    fn select(
        &self,
        mut invite: Option<i64>,
        mut check: impl FnMut(&Prospect) -> Route,
    ) -> Option<i64> {
        for p in self.0.iter().flatten() {
            match check(p) {
                Route::Ready => return Some(p.id),
                Route::Rally if invite.is_none() => invite = Some(p.id),
                _ => {}
            }
        }
        invite
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Ready,
    Rally,
    Avoid,
}

impl Pilot<'_> {
    /// Two nearby pirates can require more cover than the primary target
    /// alone. Only invite help if a full patrol could actually make the
    /// approach. A promise never counts as cover in risk().
    pub(in crate::work) fn escorts_for(&self, me: &Contact, target: &Contact) -> Option<usize> {
        let start = if self.rookie() {
            usize::from(wing::required_cover(&self.w.chart.types[&target.ty])).max(1)
        } else { 1 };
        (start..=wing::requests::ESCORTS).find(|&n| self.approach_risk(me, target, n).is_none())
    }
    fn route_to_quarry(&self, me: &Contact, target: &Contact) -> Route {
        if self.supported(me, target) {
            return Route::Ready;
        }
        if self.w.settings.clustered
            && self.w.settings.cooperation
            && self.escorts_for(me, target).is_some()
        {
            Route::Rally
        } else {
            Route::Avoid
        }
    }
    pub(super) fn next_contact_here(&self, turret: Module) -> bool {
        let Some(me) = self.c.sight.me() else {
            return false;
        };
        self.quarry(turret).is_some_and(|c| {
            c.id != self.memory.work.target
                && me.distance(&c) <= 38_000.
                && self.route_to_quarry(me, &c) != Route::Avoid
        })
    }
    pub(super) fn quarry(&self, turret: Module) -> Option<Contact> {
        let me = self.c.sight.me()?;
        let shared = self.shared_target();
        let shared_route = shared.as_ref().map(|c| self.route_to_quarry(me, c));
        if shared_route == Some(Route::Ready) {
            return shared;
        }
        let rookie = self.rookie();
        let saving = self.cautious_rookie();
        let reach = (turret.range * 0.9).clamp(500., 12_000.);
        let mut options = Options::default();
        for c in self
            .c
            .sight
            .contacts
            .values()
            .filter(|c| !c.hidden && self.rat(c))
        {
            let distance = me.distance(c);
            if distance < 82_000. {
                let k = &self.w.chart.types[&c.ty];
                options.consider(Prospect::new(c.id, k, distance, reach, rookie, saving));
            }
        }
        // A partner on the other side of a belt can have a blocked route
        // from our position. Look at other supported approaches here before
        // following them into a dead end. Publish only the final choice.
        let rally = shared
            .filter(|_| shared_route == Some(Route::Rally))
            .map(|c| c.id);
        let next = options
            .select(rally, |p| {
                self.route_to_quarry(me, &self.c.sight.contacts[&p.id])
            })
            .and_then(|id| self.visible(id));
        next.or(shared).or_else(|| self.visible(options.0[0]?.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn contact(id: i64, distance: f64, hp: f64, damage: f64, bounty: f64) -> Prospect {
        Prospect::new(
            id,
            &Kind {
                hit_points: hp,
                damage,
                bounty,
                ..Default::default()
            },
            distance,
            3_000.,
            true,
            true,
        )
    }

    #[test]
    fn a_poor_rookie_prefers_reachable_earnings_without_spending_imaginary_cover() {
        let nearby = contact(1, 5_000., 140., 3., 5_000.);
        let premium = contact(2, 8_000., 145., 3., 9_000.);
        let distant = contact(3, 54_000., 100., 2., 50_000.);
        let escort_needed = contact(4, 1_000., 120., 4., 80_000.);
        let impossible = contact(5, 100., 100., 50., 100_000.);
        let mut choices = Options::default();
        for candidate in [impossible, escort_needed, nearby, distant, premium] {
            choices.consider(candidate);
        }
        let solo = |accept: fn(i64) -> bool| {
            choices.select(None, |p| {
                if p.cover == 0 && accept(p.id) {
                    Route::Ready
                } else {
                    Route::Avoid
                }
            })
        };
        assert_eq!(solo(|_| true), Some(2));
        assert_eq!(solo(|id| id != 2), Some(1));
        assert_eq!(solo(|id| id >= 3), Some(3));
        assert_eq!(solo(|id| id >= 4), None);
        assert_eq!(escort_needed.cover, 1);
        assert_eq!(impossible.cover, u8::MAX);
    }

    #[test]
    fn a_real_second_escort_beats_a_request_or_a_blocked_first_approach() {
        let mut choices = Options::default();
        for (id, dmg) in [(1, 4.), (2, 6.), (3, 12.)] {
            choices.consider(contact(id, 12_000., 150., dmg, 6_000.));
        }
        assert_eq!(
            choices.select(Some(4), |p| match p.id {
                1 => Route::Avoid,
                2 => Route::Rally,
                _ => Route::Ready,
            }),
            Some(3)
        );
        assert_eq!(
            choices.select(None, |p| if p.id == 1 {
                Route::Avoid
            } else {
                Route::Rally
            }),
            Some(2)
        );
        assert_eq!(choices.select(Some(4), |_| Route::Rally), Some(4));
        assert_eq!(choices.select(None, |_| Route::Avoid), None);
    }
    #[test]
    fn a_crowded_belt_checks_only_four_routes_in_stable_order() {
        let mut choices = Options::default();
        for id in (1..=200).rev() {
            choices.consider(contact(id, 5_000., 130., 3., 4_000.));
        }
        let mut seen = vec![];
        assert!(
            choices
                .select(None, |p| {
                    seen.push(p.id);
                    Route::Avoid
                })
                .is_none()
        );
        assert_eq!(seen, [1, 2, 3, 4]);
    }
}
