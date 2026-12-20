//! An accepted alliance application takes a day to become effective.
//! A pending request is never resent or treated as current membership.
use super::directory::AlliancePlan;
use super::*;
use crate::{inventory, wire::Node};
use std::collections::HashSet;

fn states(root: Node<'_>, owner: i64, incoming: bool) -> HashMap<i64, i64> {
    let (scope, index) = if incoming {
        ("allianceID", "corporationID")
    } else {
        ("corporationID", "allianceID")
    };
    root.pairs()
        .filter_map(|(k, v)| {
            let row = v.row()?;
            let id = row.int(index)?;
            if row.int(scope) != Some(owner) || k.integer() != Some(id) {
                return None;
            }
            Some((id, row.int("state")?))
        })
        .collect()
}

fn outstanding(status: i64) -> bool {
    matches!(
        status,
        alliances::APPLICATION_NEW | alliances::APPLICATION_ACCEPTED
    )
}

fn history(root: Node<'_>, corporation: i64) -> Option<HashMap<i64, i64>> {
    let count = application_count(
        root,
        Some("allianceID"),
        ["allianceID", "corporationID", "state"],
    )?;
    let applied = states(root, corporation, false);
    (applied.len() == count
        && applied.values().all(|&state| {
            outstanding(state)
                || matches!(
                    state,
                    alliances::APPLICATION_EFFECTIVE | alliances::APPLICATION_REJECTED
                )
        }))
    .then_some(applied)
}

// The fee comes out of the first corporate division. A CEO can contribute
// only the missing cents, retaining at least 40% of their personal balance.
fn contribution(assets: f64, wallet: f64) -> Option<f64> {
    if !assets.is_finite() || !wallet.is_finite() || assets < 0. || wallet < 0. {
        return None;
    }
    let gap = (alliances::ALLIANCE_COST_MINOR - (assets * 100.).round() as i64).max(0);
    (gap as f64 <= (wallet * 100.).round() * 0.6).then_some(gap as f64 / 100.)
}

impl Pilot<'_> {
    pub(super) async fn alliance_business(&mut self, me: &Session) -> Result<()> {
        if me.alliance > 0 {
            return self.alliance_applications(me).await;
        }
        let directory = &self.w.fleet.network.directory;
        let response = self
            .c
            .bound(CORP, "GetAllianceApplications", vec![])
            .await?;
        let Some(history) = history(response.root(), me.corp) else {
            return Ok(());
        };
        if history.values().any(|&s| outstanding(s)) || !self.still_here(me) {
            return Ok(());
        }
        let excluded = history.into_keys().collect::<HashSet<_>>();
        let target = directory.lock().unwrap().ally(me, &excluded, now());
        if target == AlliancePlan::Wait {
            return Ok(());
        }
        if let AlliancePlan::Apply(ally) = target {
            self.c
                .bound(
                    CORP,
                    "ApplyToJoinAlliance",
                    vec![
                        I(ally),
                        Text("We would like to work with your member corporations.".into()),
                    ],
                )
                .await?;
            if self.still_here(me) {
                let after = self
                    .c
                    .bound(CORP, "GetAllianceApplications", vec![])
                    .await?;
                if states(after.root(), me.corp, false)
                    .get(&ally)
                    .is_some_and(|&state| outstanding(state))
                {
                    self.record.event("Applied to join an alliance");
                }
            }
            return Ok(());
        }
        if self.fit.ty == 670 {
            return Ok(());
        }
        let balance = self.division_balance().await?;
        if !self.still_here(me) {
            return Ok(());
        }
        let wallet = if balance < ALLIANCE_FEE {
            if self.memory.social.next_support > now()
                || contribution(balance, self.cash()).is_none()
            {
                return Ok(());
            }
            inventory::wallet(self.c, self.record).await?
        } else {
            0.
        };
        let Some(gap) = contribution(balance, wallet) else {
            return Ok(());
        };
        if !self.still_here(me) || !directory.lock().unwrap().register_alliance(now()) {
            return Ok(());
        }
        let key = mix(me.corp as u64) ^ (now() / 900);
        let Some((name, ticker)) = name_and_ticker(self.c, key, true).await? else {
            return Ok(());
        };
        if !self.still_here(me) {
            return Ok(());
        }
        if gap > 0. {
            // Keep the limit across reconnects, including a lost GiveCash reply.
            self.memory.social.next_support = now() + 86_400;
            self.c
                .service(
                    "account",
                    "GiveCash",
                    vec![
                        I(me.corp),
                        F(gap),
                        Text("Alliance registration".into()),
                        I(corp::FIRST_DIVISION),
                    ],
                )
                .await?;
            inventory::wallet(self.c, self.record).await?;
            if !self.still_here(me) || self.division_balance().await? < ALLIANCE_FEE {
                return Ok(());
            }
        }
        if !self.still_here(me) {
            return Ok(());
        }
        self.c
            .bound(
                CORP,
                "CreateAlliance",
                vec![
                    Text(name.clone()),
                    Text(ticker),
                    Text("Independent corporations working together.".into()),
                    Text(String::new()),
                ],
            )
            .await?;
        let result = self.c.bound(CORP, "GetCorporation", vec![]).await?;
        if let Some(row) = result.root().row()
            && row.int("corporationID") == Some(me.corp)
            && let Some(id) = row.int("allianceID").filter(|&id| id > 0)
            && let Some(alliance) = self
                .c
                .service(ALLIANCE, "GetAlliance", vec![I(id)])
                .await?
                .root()
                .row()
            && alliance.int("allianceID") == Some(id)
            && alliance.int("creatorCorpID") == Some(me.corp)
            && alliance.int("creatorCharID") == Some(me.character)
            && alliance.text("allianceName") == Some(name.as_str())
        {
            self.record.event(format!("Registered alliance · {name}"));
        }
        Ok(())
    }

    async fn division_balance(&mut self) -> Result<f64> {
        self.c
            .service(
                "account",
                "GetCashBalance",
                vec![B(true), I(corp::FIRST_DIVISION)],
            )
            .await?
            .root()
            .float()
            .context("No corporation wallet")
    }

    async fn alliance_applications(&mut self, me: &Session) -> Result<()> {
        let directory = &self.w.fleet.network.directory;
        let details = self.c.bound(ALLIANCE, "GetAlliance", vec![]).await?;
        let executor = details.root().row().is_some_and(|row| {
            row.int("allianceID") == Some(me.alliance)
                && row.int("executorCorpID") == Some(me.corp)
                && row.int("deleted") == Some(0)
        });
        if !self.still_here(me) {
            return Ok(());
        }
        directory
            .lock()
            .unwrap()
            .confirm_executor(me, executor, now());
        if !executor {
            return Ok(());
        }
        let requests = self.c.bound(ALLIANCE, "GetApplications", vec![]).await?;
        let pending = states(requests.root(), me.alliance, true);
        let applicant = {
            let directory = directory.lock().unwrap();
            pending
                .into_iter()
                .filter_map(|(corp, state)| {
                    (state == alliances::APPLICATION_NEW
                        && corp != me.corp
                        && directory.independent(corp, now()))
                    .then_some(corp)
                })
                .min()
        };
        let Some(applicant) = applicant else {
            return Ok(());
        };
        if !self.still_here(me) {
            return Ok(());
        }
        self.c
            .bound(
                ALLIANCE,
                "UpdateApplication",
                vec![
                    I(applicant),
                    Text("Welcome to the alliance.".into()),
                    I(alliances::APPLICATION_ACCEPTED),
                ],
            )
            .await?;
        if !self.still_here(me) {
            return Ok(());
        }
        let after = self.c.bound(ALLIANCE, "GetApplications", vec![]).await?;
        if states(after.root(), me.alliance, true).get(&applicant)
            == Some(&alliances::APPLICATION_ACCEPTED)
        {
            self.record
                .event("Alliance application accepted · awaiting activation");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::test_rows::rowset;
    #[test]
    fn an_empty_executor_inbox_cannot_authorize_an_alliance_fee() {
        let columns = ["allianceID", "corporationID", "state"];
        let inbox = rowset(columns, &[], Some("corporationID"));
        assert!(history(inbox.root(), 1).is_none());
        let unrelated = rowset(
            ["allianceID", "corporationID", "chosenExecutorID"],
            &[],
            Some("allianceID"),
        );
        assert!(history(unrelated.root(), 1).is_none());
    }

    #[test]
    fn registration_requires_the_entire_application_history() {
        let columns = ["allianceID", "corporationID", "state"];
        let key = Some("allianceID");
        assert_eq!(
            history(rowset(columns, &[], key).root(), 1),
            Some(HashMap::new())
        );
        assert!(history(rowset(columns, &[], None).root(), 1).is_none());
        let pending = rowset(
            columns,
            &[(7, [7, 1, alliances::APPLICATION_ACCEPTED])],
            key,
        );
        assert_eq!(
            history(pending.root(), 1).unwrap().get(&7),
            Some(&alliances::APPLICATION_ACCEPTED)
        );
        let foreign = rowset(
            columns,
            &[(7, [7, 2, alliances::APPLICATION_ACCEPTED])],
            key,
        );
        assert!(history(foreign.root(), 1).is_none());
        let bad = rowset(columns, &[(7, [7, 1, 999])], key);
        assert!(history(bad.root(), 1).is_none());
    }
    #[test]
    fn alliance_inbox_and_outbox_are_indexed_by_opposite_parties() {
        let columns = ["allianceID", "corporationID", "state"];
        let outgoing = rowset(
            columns,
            &[
                (7, [7, 1, alliances::APPLICATION_ACCEPTED]),
                (8, [8, 1, alliances::APPLICATION_REJECTED]),
                (9, [9, 2, alliances::APPLICATION_NEW]),
            ],
            Some("allianceID"),
        );
        let applied = states(outgoing.root(), 1, false);
        assert_eq!(applied.len(), 2);
        assert!(outstanding(applied[&7]));
        assert!(!outstanding(applied[&8]));
        let incoming = rowset(
            columns,
            &[
                (1, [7, 1, alliances::APPLICATION_NEW]),
                (2, [7, 2, alliances::APPLICATION_EFFECTIVE]),
                (3, [8, 3, alliances::APPLICATION_NEW]),
            ],
            Some("corporationID"),
        );
        let inbox = states(incoming.root(), 7, true);
        assert_eq!(inbox.len(), 2);
        assert!(outstanding(inbox[&1]));
        assert!(!outstanding(inbox[&2]));
    }
    #[test]
    fn first_division_has_to_cover_the_real_fee_without_a_second_gift() {
        assert_eq!(contribution(ALLIANCE_FEE, 0.), Some(0.));
        assert_eq!(contribution(ALLIANCE_FEE - 60., 100.), Some(60.));
        assert_eq!(contribution(ALLIANCE_FEE - 60.01, 100.), None);
        assert_eq!(contribution(ALLIANCE_FEE - 0.01, 100.), Some(0.01));
        assert_eq!(contribution(0., 0.), None);
        assert_eq!(contribution(f64::NAN, ALLIANCE_FEE * 3.), None);
    }
}
