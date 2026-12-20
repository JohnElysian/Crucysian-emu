//! Corporation decisions use a current corporation row and the personal
//! application list. Executives publish their own headquarters and vacancies.
use super::*;
use crate::{inventory, wire::Node};
use std::collections::HashSet;

fn trained_capacity(skills: &HashMap<i64, i64>) -> i64 {
    // UpdateCorporationAbilities copies the CEO's management skills to the
    // corporation. The returned corporation row decides the actual limit.
    [(3363, 10), (3364, 50), (3365, 200), (3731, 1000)]
        .into_iter()
        .map(|(id, seats)| seats * skills.get(&id).copied().unwrap_or(0).clamp(0, 5))
        .sum()
}

fn can_expand(company: Company, skills: &HashMap<i64, i64>) -> bool {
    let seats = trained_capacity(skills);
    seats > company.limit
        || (seats == company.limit
            && company.allowed_races & 15 != 15
            && skills.get(&3368).is_some_and(|&lvl| lvl > 0))
}

fn application_text(job: Career, s: &crate::settings::Settings) -> &'static str {
    match job {
        Career::Miner if s.mining => "I work the belts and can supply local ore.",
        Career::Hauler if s.hauling => "Happy to help with local freight.",
        Career::Trader if s.trading => "I can help with the regional market.",
        Career::Salvager if s.salvage => "I can help with salvage.",
        _ => "Interested in joining your local operations.",
    }
}

pub(super) fn member_corp(root: Node<'_>, character: i64) -> Option<i64> {
    let row = root.row()?;
    if row.int("characterID") != Some(character) {
        return None;
    }
    row.int("corporationID").filter(|&id| id > 0)
}

fn my_applications(root: Node<'_>, character: i64) -> Option<HashMap<i64, i64>> {
    let count = application_count(root, None, ["corporationID", "characterID", "status"])?;
    let mut history = HashMap::new();
    for item in root.items() {
        let row = item.row()?;
        if row.int("characterID") != Some(character) {
            return None;
        }
        history.insert(row.int("corporationID")?, row.int("status")?);
    }
    (history.len() == count).then_some(history)
}

fn applicants(root: Node<'_>, corporation: i64) -> HashSet<i64> {
    root.pairs()
        .filter_map(|(key, value)| {
            let row = value.row()?;
            let id = row.int("characterID")?;
            (key.integer() == Some(id)
                && row.int("corporationID") == Some(corporation)
                && row.int("status") == Some(corp::APPLIED_BY_CHARACTER))
            .then_some(id)
        })
        .collect()
}

// A failed history read or a change of plans must not block another applicant
// for ten minutes. Keep the reservation through submission, never a mutex guard.
struct ApplicationPlan<'a> {
    directory: &'a Mutex<Directory>,
    character: i64,
    target: Option<i64>,
}
impl Network {
    fn plan_application(
        &self,
        me: &Session,
        solvent: bool,
        rejected: &HashSet<i64>,
        at: u64,
    ) -> Option<ApplicationPlan<'_>> {
        let mut directory = self.directory.lock().unwrap();
        let target = directory.reserve_seat(me, at, rejected);
        if target.is_none() && (!solvent || !directory.founder(me, at, rejected)) {
            return None;
        }
        Some(ApplicationPlan {
            directory: &self.directory,
            character: me.character,
            target,
        })
    }
}
impl ApplicationPlan<'_> {
    // A lost reply can hide a committed application. Once submission starts,
    // retain the seat until the CEO sees the application or the hold expires.
    fn begin_submission(mut self) -> Option<i64> {
        self.target.take()
    }
}
impl Drop for ApplicationPlan<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.target {
            self.directory.lock().unwrap().release(id, self.character);
        }
    }
}

impl Pilot<'_> {
    pub(super) fn still_here(&self, before: &Session) -> bool {
        let me = &self.c.session;
        before.character == me.character
            && before.corp == me.corp
            && before.alliance == me.alliance
            && before.station == me.station
            && me.station > 0
            && !self.record.interrupted()
            && !self.memory.end_shift
    }

    async fn company(&mut self, me: &Session) -> Result<Option<Company>> {
        let info = self.c.bound(CORP, "GetCorporation", vec![]).await?;
        let row = info
            .root()
            .row()
            .context("Corporation details unavailable")?;
        if !self.still_here(me)
            || row.int("corporationID") != Some(me.corp)
            || row.int("ceoID") != Some(me.character)
            || row.int("deleted").is_some_and(|flag| flag != 0)
        {
            return Ok(None);
        }
        self.memory.social.founded = if row.int("creatorID") == Some(me.character) {
            me.corp
        } else {
            0
        };
        let home = row
            .int("stationID")
            .and_then(|id| self.station(id))
            .map_or(me.system, |d| d.system);
        let region = self
            .w
            .chart
            .systems
            .get(&home)
            .map_or(me.region, |s| s.region);
        Ok(Some(Company {
            id: me.corp,
            ceo: me.character,
            system: home,
            region,
            members: row
                .int("memberCount")
                .filter(|&n| n >= 1)
                .context("Missing member count")?,
            limit: row
                .int("memberLimit")
                .filter(|&n| n >= 1)
                .context("Missing membership limit")?,
            allowed_races: row
                .int("allowedMemberRaceIDs")
                .filter(|&mask| (1..=15).contains(&mask))
                .context("Missing recruitment eligibility")?,
            recruiting: row.int("isRecruiting") == Some(1),
            alliance: row.int("allianceID").unwrap_or(0),
        }))
    }

    pub(super) async fn meeting(&mut self) -> Result<()> {
        let me = self.c.session.clone();
        let s = &self.w.settings;
        if !is_player_corporation(me.corp) {
            if s.corporations {
                self.apply_or_found(&me).await?;
            }
            return Ok(());
        }
        let network = &self.w.fleet.network;
        let Some(mut company) = self.company(&me).await? else {
            network
                .directory
                .lock()
                .unwrap()
                .withdraw(me.corp, me.character);
            // A member has no CEO business. Recheck infrequently for a
            // leadership transition, with a faster check on a session move.
            self.memory.social.next_meeting = now() + 1200 + mix(me.character as u64) % 600;
            return Ok(());
        };
        if s.corporations && can_expand(company, &self.fit.skills) {
            let result = self
                .c
                .bound(CORP, "UpdateCorporationAbilities", vec![])
                .await?;
            if !self.still_here(&me) || result.root().integer() != Some(1) {
                return Ok(());
            }
            let Some(after) = self.company(&me).await? else {
                return Ok(());
            };
            if after.limit > company.limit {
                self.record
                    .event(format!("Corporation capacity increased to {}", after.limit));
            }
            if after.allowed_races == 15 && company.allowed_races != 15 {
                self.record.event("Recruiting pilots of all four races");
            }
            company = after;
        }
        let mut pending = if s.corporations && company.recruiting && company.members < company.limit
        {
            let incoming = self.c.bound(CORP, "GetApplications", vec![]).await?;
            applicants(incoming.root(), me.corp)
        } else {
            HashSet::new()
        };
        if !self.still_here(&me) {
            return Ok(());
        }
        {
            let known = self.w.fleet.known.lock().unwrap();
            pending.retain(|id| *id != me.character && known.contains_key(id));
        }
        let round = now() / 180;
        let pick = pending
            .iter()
            .copied()
            .min_by_key(|id| mix(*id as u64 ^ round));
        let waiting = pending.len();
        network
            .directory
            .lock()
            .unwrap()
            .publish(company, pending, now());
        if let Some(character) = pick {
            self.accept_pilot(&me, character).await?;
            if waiting > 1 {
                self.memory.social.next_meeting = now() + 45 + mix(me.character as u64) % 20;
            }
        }
        if yards::enabled(s) && pick.is_none() && self.still_here(&me) {
            Box::pin(self.board_meeting(&me, company)).await?;
        }
        if s.alliances
            && me.alliance == company.alliance
            && self.memory.social.next_alliance <= now()
            && self.still_here(&me)
        {
            self.memory.social.next_alliance = now() + 900 + mix(me.character as u64) % 60;
            self.alliance_business(&me).await?;
        }
        Ok(())
    }

    async fn accept_pilot(&mut self, me: &Session, character: i64) -> Result<()> {
        // An older application can outlive a change of employer. Only admit
        // our own applicant if they are still in an NPC corporation.
        let before = self.c.bound(CORP, "GetMember", vec![I(character)]).await?;
        if !self.still_here(me)
            || member_corp(before.root(), character).is_none_or(is_player_corporation)
        {
            return Ok(());
        }
        self.c
            .bound(
                CORP,
                "UpdateApplicationOffer",
                vec![
                    I(character),
                    Text("Welcome aboard.".into()),
                    I(corp::ACCEPTED_BY_CORPORATION),
                ],
            )
            .await?;
        if !self.still_here(me) {
            return Ok(());
        }
        let after = self.c.bound(CORP, "GetMember", vec![I(character)]).await?;
        if member_corp(after.root(), character) == Some(me.corp) {
            self.w
                .fleet
                .network
                .directory
                .lock()
                .unwrap()
                .joined(me.corp, character);
            self.record
                .event("Accepted a new pilot into the corporation");
        }
        Ok(())
    }

    async fn apply_or_found(&mut self, me: &Session) -> Result<()> {
        let network = &self.w.fleet.network;
        let solvent = self.fit.ty != 670
            && self.cash() >= FOUNDER_RESERVE
            && self.fit.skills.get(&3363).is_some_and(|lvl| *lvl >= 1);
        let Some(plan) = network.plan_application(me, solvent, &self.memory.social.rejected, now())
        else {
            return Ok(());
        };
        let applications = self.c.bound(CORP, "GetMyApplications", vec![]).await?;
        let Some(history) = my_applications(applications.root(), me.character) else {
            return Ok(());
        };
        let pending = history
            .values()
            .any(|&status| status != corp::REJECTED_BY_CORPORATION);
        self.memory.social.rejected = history
            .into_iter()
            .filter_map(|(id, status)| (status == corp::REJECTED_BY_CORPORATION).then_some(id))
            .collect();
        if pending {
            self.memory.social.next_meeting = now() + 900 + mix(me.character as u64) % 120;
        }
        if pending
            || plan
                .target
                .is_some_and(|id| self.memory.social.rejected.contains(&id))
            || !self.still_here(me)
        {
            return Ok(());
        }
        if let Some(id) = plan.begin_submission() {
            let words = application_text(self.career, &self.w.settings);
            self.c
                .bound(CORP, "InsertApplication", vec![I(id), Text(words.into())])
                .await?;
            if self.still_here(me) {
                let actual = self.c.bound(CORP, "GetMyApplications", vec![]).await?;
                if my_applications(actual.root(), me.character)
                    .is_some_and(|rows| rows.get(&id) == Some(&corp::APPLIED_BY_CHARACTER))
                {
                    self.record.event("Applied to a player corporation");
                }
            }
            return Ok(());
        }
        let funds = inventory::wallet(self.c, self.record).await?;
        if !self.still_here(me) || funds < FOUNDER_RESERVE {
            return Ok(());
        }
        self.memory.social.generation += 1;
        let seed = mix(me.character as u64) ^ self.memory.social.generation;
        let Some((name, ticker)) = name_and_ticker(self.c, seed, false).await? else {
            return Ok(());
        };
        if !self.still_here(me) {
            return Ok(());
        }
        let description = format!(
            "Based in {}. Open to local pilots.",
            self.w.chart.system_name(me.system)
        );
        self.c
            .bound(
                CORP,
                "AddCorporation",
                vec![
                    Text(name.clone()),
                    Text(ticker),
                    Text(description),
                    Text(String::new()),
                    F(0.03),
                    Nil,
                    Nil,
                    Nil,
                    Nil,
                    Nil,
                    Nil,
                    Nil,
                    B(true),
                ],
            )
            .await?;
        inventory::wallet(self.c, self.record).await?;
        let after = self.c.session.clone();
        if after.character == me.character
            && is_player_corporation(after.corp)
            && let Some(row) = self
                .c
                .bound(CORP, "GetCorporation", vec![])
                .await?
                .root()
                .row()
            && row.int("corporationID") == Some(after.corp)
            && row.int("ceoID") == Some(me.character)
            && row.int("creatorID") == Some(me.character)
            && row.text("corporationName") == Some(name.as_str())
        {
            self.record.event(format!("Founded {name}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::test_rows::rowset;

    #[test]
    fn update_can_expand_eligibility_without_adding_seats() {
        let mut company = Company {
            limit: 10,
            allowed_races: 1,
            ..Default::default()
        };
        let skills = HashMap::from([(3363, 1), (3368, 1)]);
        assert!(can_expand(company, &skills));
        company.allowed_races = 15;
        assert!(!can_expand(company, &skills));
        company.limit = 20;
        company.allowed_races = 1;
        assert!(!can_expand(company, &skills));
    }

    #[test]
    fn only_a_submitted_application_keeps_the_last_vacancy() {
        let network = Network::default();
        let empty = HashSet::new();
        let company = Company {
            id: 98_000_001,
            ceo: 90_000_003,
            region: 10,
            members: 9,
            limit: 10,
            allowed_races: 1,
            recruiting: true,
            ..Default::default()
        };
        network
            .directory
            .lock()
            .unwrap()
            .publish(company, HashSet::new(), 10);
        let mut me = Session::default();
        me.region = 10;
        me.race = 1;
        me.character = 90_000_001;
        let first = network.plan_application(&me, false, &empty, 11).unwrap();
        me.character += 1;
        assert!(network.plan_application(&me, false, &empty, 12).is_none());
        // The first pilot disconnects during GetMyApplications.
        drop(first);
        let second = network.plan_application(&me, false, &empty, 13).unwrap();
        assert_eq!(second.begin_submission(), Some(company.id));
        me.character -= 1;
        assert!(network.plan_application(&me, false, &empty, 14).is_none());
        assert!(network.plan_application(&me, false, &empty, 614).is_some());
    }

    #[test]
    fn an_empty_unrelated_rowset_cannot_authorize_a_corporation_fee() {
        let unrelated = rowset(["characterID", "corporationID", "memberCount"], &[], None);
        assert!(my_applications(unrelated.root(), 1).is_none());
    }

    #[test]
    fn personal_application_history_distinguishes_empty_from_wrong_or_foreign_rows() {
        let columns = ["corporationID", "characterID", "status"];
        let empty = rowset(columns, &[], None);
        assert_eq!(my_applications(empty.root(), 1), Some(HashMap::new()));
        let wrong = rowset(columns, &[], Some("characterID"));
        assert_eq!(my_applications(wrong.root(), 1), None);
        let pending = rowset(columns, &[(10, [10, 1, corp::APPLIED_BY_CHARACTER])], None);
        assert_eq!(
            my_applications(pending.root(), 1).unwrap()[&10],
            corp::APPLIED_BY_CHARACTER
        );
        assert_eq!(my_applications(pending.root(), 2), None);
    }

    #[test]
    fn corporate_inbox_requires_the_matching_row_key_and_live_application() {
        let reply = rowset(
            ["corporationID", "characterID", "status"],
            &[
                (1, [10, 1, corp::APPLIED_BY_CHARACTER]),
                (2, [10, 2, corp::REJECTED_BY_CORPORATION]),
                (3, [11, 3, corp::APPLIED_BY_CHARACTER]),
                (4, [10, 5, corp::APPLIED_BY_CHARACTER]),
            ],
            Some("characterID"),
        );
        assert_eq!(applicants(reply.root(), 10), HashSet::from([1]));
        let member = reply.root().key(1).unwrap();
        assert_eq!(member_corp(member, 1), Some(10));
        assert_eq!(member_corp(member, 2), None);
    }

    #[test]
    fn training_capacity_uses_only_management_skills() {
        let mut skills = HashMap::from([(3363, 1), (3368, 2)]);
        assert_eq!(trained_capacity(&skills), 10);
        skills.extend([(3363, 5), (3364, 1), (3365, 2), (3731, 1)]);
        assert_eq!(trained_capacity(&skills), 1500);
    }
}
