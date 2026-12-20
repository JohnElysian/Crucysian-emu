//! Optional decisions about the next trip. Only a small closed vocabulary
//! crosses the boundary. No chat, character names, commands, IDs or tools.
mod budget;
mod http;
use crate::{
    identity::mix,
    overview::Desk,
    pilot::{Career, Pilot},
    settings::{self, Installed, now},
};
use anyhow::{Context, Result, ensure};
pub(crate) use budget::minimum_cents;
use budget::{Ledger, Tariff};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::File,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
};
use tokio::sync::{Semaphore, oneshot};
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    goal: String,
}
struct Question {
    allowed: Vec<Career>,
    context: Value,
}
fn request(q: &Question, model: &str, t: Tariff) -> Result<Vec<u8>> {
    let choices = q.allowed.iter().map(|c| c.label()).collect::<Vec<_>>();
    ensure!(choices.len() >= 2, "No choice needed");
    let body = serde_json::to_vec(&json!({
        "model":model,"store":false,"service_tier":"default",
        "instructions":"Choose one role for the next trip in a space economy game. Balance earnings, useful market supply, ship safety and variety. Respect the pilot's career, local conditions and cash. The pilot manages any production orders separately. Return only the selected goal.",
        "input":q.context.to_string(),
        "reasoning":{"effort":if t.max_output==128{"none"}else{"low"}},
        "max_output_tokens":t.max_output,
        "text":{"format":{"name":"trip","type":"json_schema","strict":true,"schema":{
            "type":"object","properties":{"goal":{"type":"string","enum":choices}},
            "required":["goal"],"additionalProperties":false
        }}}
    }))?;
    ensure!(body.len() <= 1400, "Decision description too long");
    Ok(body)
}
fn read_goal(value: &Value, choices: &[Career]) -> Option<Career> {
    if value.get("status")?.as_str()? != "completed" {
        return None;
    }
    let mut selected = None;
    for item in value.get("output")?.as_array()? {
        match item.get("type")?.as_str()? {
            "reasoning" => continue,
            "message" if item.get("role")?.as_str()? == "assistant" => {}
            _ => return None,
        }
        for part in item.get("content")?.as_array()? {
            if selected.is_some() || part.get("type")?.as_str()? != "output_text" {
                return None;
            }
            let action: Selection = serde_json::from_str(part.get("text")?.as_str()?).ok()?;
            selected = Some(*choices.iter().find(|c| c.label() == action.goal)?);
        }
    }
    selected
}
struct Remote {
    _lock: File,
    key: Zeroizing<Vec<u8>>,
    approved: Installed,
    tariff: Tariff,
    ledger: Mutex<Ledger>,
    desk: Arc<Desk>,
    backoff: AtomicU64,
    failures: AtomicUsize,
    available: Arc<Semaphore>,
}
impl Remote {
    fn new(installed: &Installed, desk: &Arc<Desk>) -> Result<Self> {
        let lock = settings::lock("advice.lock")?;
        let key = installed.api_key()?.context("No API key")?;
        ensure!(
            installed.settings.enabled && installed.settings.ai,
            "Paid decisions are off"
        );
        let ledger = Ledger::open("runtime/pilots/api-ledger.json", now())?;
        let tariff = Tariff::for_model(&installed.settings)?;
        ledger.publish(desk, tariff);
        Ok(Self {
            _lock: lock,
            key,
            approved: installed.clone(),
            tariff,
            ledger: Mutex::new(ledger),
            desk: desk.clone(),
            backoff: AtomicU64::new(0),
            failures: AtomicUsize::new(0),
            available: Arc::new(Semaphore::new(8)),
        })
    }
    fn paused(&self) -> bool {
        self.backoff.load(Relaxed) > now()
            || self.desk.stopped_ai.load(Relaxed)
            || self.desk.shutdown.load(Relaxed)
            || self.desk.pressure.load(Relaxed)
    }
    fn stop(&self, msg: &str) {
        if !self.desk.stopped_ai.swap(true, Relaxed) {
            self.desk.event(msg);
        }
    }
    fn failure(&self) {
        if self.failures.fetch_add(1, Relaxed) >= 3 {
            self.stop("Paid decisions stopped · repeated API errors");
        } else {
            self.backoff.fetch_max(now() + 120, Relaxed);
            self.desk
                .event("Paid decisions paused for two minutes · no usable API response");
        }
    }
    fn decide(&self, slot: usize, q: &Question) -> Result<Option<Career>> {
        if self.paused() || !self.desk.can_think(slot) {
            return Ok(None);
        }
        let body = request(q, &self.approved.settings.model, self.tariff)?;
        // Check again in the worker, as the owner might have removed the
        // key, disabled paid decisions, or reduced the cap since dispatch.
        let config = Installed::load()?;
        if config != self.approved {
            self.stop("Paid decisions stopped · settings changed");
            return Ok(None);
        }
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| anyhow::anyhow!("Budget unavailable"))?;
        if self.paused() || !self.desk.can_think(slot) {
            return Ok(None);
        }
        let Some(receipt) = ledger.reserve(now(), self.tariff)? else {
            ledger.publish(&self.desk, self.tariff);
            self.backoff.fetch_max(now() + 60, Relaxed);
            return Ok(None);
        };
        ledger.publish(&self.desk, self.tariff);
        drop(ledger);
        if self.paused() || !self.desk.can_think(slot) {
            let mut ledger = self
                .ledger
                .lock()
                .map_err(|_| anyhow::anyhow!("Budget unavailable"))?;
            ledger.settle(receipt, 0)?;
            ledger.publish(&self.desk, self.tariff);
            return Ok(None);
        }
        self.desk
            .header
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .ai_calls += 1;
        let (code, reply) = match http::post(&self.key, &body) {
            Ok(r) => r,
            Err(_) => {
                self.failure();
                return Ok(None);
            }
        };
        if code != 200 {
            if matches!(code, 400 | 401 | 403 | 404) {
                self.stop("Paid decisions stopped · check your API key, model and access in Setup");
            } else {
                self.failure();
            }
            return Ok(None);
        }
        let parsed: Value = serde_json::from_slice(&reply)?;
        let usage = &parsed["usage"];
        let cost = self
            .tariff
            .charge(usage)
            .context("Unexpected token usage")?;
        ensure!(
            parsed
                .get("service_tier")
                .and_then(Value::as_str)
                .is_none_or(|v| v == "default"),
            "Unexpected API tier"
        );
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| anyhow::anyhow!("Budget unavailable"))?;
        ledger.settle(receipt, cost)?;
        ledger.publish(&self.desk, self.tariff);
        drop(ledger);
        let goal = read_goal(&parsed, &q.allowed);
        if goal.is_some() {
            self.desk
                .header
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .ai_choices += 1;
            self.failures.store(0, Relaxed);
        } else {
            self.failure();
        }
        Ok(goal)
    }
}
pub struct Advisor(Option<Arc<Remote>>);
impl Advisor {
    pub fn start(installed: &Installed, desk: &Arc<Desk>) -> Self {
        if !installed.settings.ai || !installed.settings.enabled {
            return Self(None);
        }
        match Remote::new(installed, desk) {
            Ok(remote) => Self(Some(Arc::new(remote))),
            Err(_) => {
                desk.stopped_ai.store(true, Relaxed);
                desk.event("Paid decisions unavailable · check your key and budget journal");
                Self(None)
            }
        }
    }
}
#[derive(Default)]
pub struct Plan {
    next: u64,
    pending: Option<oneshot::Receiver<Option<Career>>>,
    selected: Option<Career>,
}
impl Pilot<'_> {
    fn options(&self) -> Vec<Career> {
        use Career::*;
        let s = &self.w.settings;
        let safe = self.fit.armor > 0.85
            && self.fit.hull > 0.94
            && self.fit.shield > 0.75
            && self.memory.work.stay_safe_until <= now();
        let has_funds = self.cash() >= 1000.;
        if self.fit.ty == 670 {
            return vec![];
        }
        [
            (Miner, s.mining && self.fit.miner.is_some()),
            (
                Hunter,
                s.ratting && safe && self.fit.ready_turret().is_some(),
            ),
            (Trader, s.trading && has_funds),
            (
                Hauler,
                s.hauling
                    && self.fit.capacity > 0.
                    && (has_funds || !self.memory.trade.pickups.is_empty()),
            ),
            (
                Salvager,
                (s.salvage && self.fit.salvager.is_some() || s.looting) && safe,
            ),
            (
                Scout,
                s.pvp
                    && safe
                    && self.fit.ready_turret().is_some()
                    && (self.short_watch_due()
                        || !self.cautious_rookie() && (!s.ambushes || self.fit.scanner.is_some())),
            ),
        ]
        .into_iter()
        .filter_map(|(c, can)| can.then_some(c))
        .collect()
    }
    /// The actor never waits for a remote model, including during combat.
    pub fn consider(&mut self) {
        let Some(remote) = self.w.advisor.0.as_ref() else {
            return;
        };
        if let Some(mut pending) = self.memory.plan.pending.take() {
            match pending.try_recv() {
                Ok(selected) => self.memory.plan.selected = selected,
                Err(oneshot::error::TryRecvError::Empty) => {
                    self.memory.plan.pending = Some(pending);
                    return;
                }
                Err(oneshot::error::TryRecvError::Closed) => {}
            }
        }
        let at = now();
        let interval = u64::from(self.w.settings.ai_minutes) * 60;
        if self.memory.plan.next == 0 {
            self.memory.plan.next = at + mix(self.slot as u64) % interval;
        }
        if at < self.memory.plan.next || remote.paused() {
            return;
        }
        // Only spend when a new trip is coming up. Don't repeatedly pay
        // for unused choices during a long patrol, mining cycle or delivery.
        let docking = self.c.session.station > 0
            || self.memory.helm.course.is_some_and(|d| {
                matches!(d.place, crate::navigation::Place::Station(_))
                    && d.system == self.c.session.system
            });
        if !docking
            || self.memory.trade.outfitter.is_some()
            || !self.memory.trade.pickups.is_empty()
        {
            return;
        }
        self.memory.plan.selected = None;
        self.memory.plan.next = at + 15 + mix(self.slot as u64 ^ at) % 15;
        let allowed = self.options();
        if allowed.len() < 2 {
            return;
        }
        let Ok(permit) = remote.available.clone().try_acquire_owned() else {
            return;
        };
        let local_bids = if self.w.settings.sells() {
            self.w
                .fleet
                .exchange
                .materials(self.c.session.region)
                .iter()
                .filter(|o| o.system == self.c.session.system && !self.memory.trade.has_order(o.id))
                .count()
        } else {
            0
        };
        let row = self.record.row();
        let context = json!({"career":self.career.label(),"current":self.duty().label(),
            "isk":row.wallet.round() as i64,"ore_mined":row.ore,"purchases":row.purchases,"sales":row.sold,
            "open_orders":self.memory.trade.open_count(),"awaiting_pickup":self.memory.trade.pickups.len(),
            "system_security_tenths":self.system().map(|s|s.security),"docked":row.docked,
            "hold_m3":self.fit.capacity.round() as i64,"skills":self.fit.skills.len(),
            "local_material_bids":local_bids,"shield_percent":(self.fit.shield*100.).round() as i64,
            "armor_percent":(self.fit.armor*100.).round() as i64,"risk_tolerance":mix(self.slot as u64)%10});
        drop(row);
        let q = Question { allowed, context };
        let (tx, rx) = oneshot::channel();
        self.memory.plan.next = at + interval;
        self.memory.plan.pending = Some(rx);
        let remote = remote.clone();
        let slot = self.slot;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if tx.is_closed() {
                return;
            }
            match remote.decide(slot, &q) {
                Ok(selection) => {
                    let _ = tx.send(selection);
                }
                Err(_) => {
                    remote.stop("Paid decisions stopped · check the cost journal and API usage")
                }
            }
        });
    }
    pub fn apply_plan(&mut self) {
        let Some(goal) = self.memory.plan.selected.take() else {
            return;
        };
        if self.w.desk.stopped_ai.load(Relaxed)
            || self.record.interrupted()
            || now() > self.memory.plan.next
            || !self.options().contains(&goal)
        {
            return;
        }
        self.memory.work.duty = Some(goal);
        self.w
            .desk
            .header
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .ai_applied += 1;
        self.record
            .event(format!("AI trip choice · {}", goal.label()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_available_choices_from_a_complete_response() {
        let mut answer = json!({"status":"completed","output":[{"type":"reasoning"},{"type":"message",
            "role":"assistant","content":[{"type":"output_text","text":"{\"goal\":\"Miner\"}"}]}]});
        assert_eq!(read_goal(&answer, &[Career::Miner]), Some(Career::Miner));
        assert_eq!(read_goal(&answer, &[Career::Trader]), None);
        answer["status"] = json!("incomplete");
        assert_eq!(read_goal(&answer, &[Career::Miner]), None);
        answer["status"] = json!("completed");
        answer["output"][1]["content"][0]["text"] =
            json!("{\"goal\":\"Miner\",\"message\":\"test\"}");
        assert_eq!(read_goal(&answer, &[Career::Miner]), None);
        answer["output"][1]["content"][0]["type"] = json!("refusal");
        assert_eq!(read_goal(&answer, &[Career::Miner]), None);
    }
    #[test]
    fn a_full_set_of_trip_choices_fits_the_prepaid_input_limit() -> Result<()> {
        use Career::*;
        let q = Question {
            allowed: vec![Miner, Hunter, Trader, Hauler, Salvager, Scout],
            context: json!({"career":Hunter.label(),"current":Hunter.label(),
                "isk":i64::MAX,"ore_mined":u64::MAX,"purchases":u64::MAX,"sales":u64::MAX,
                "open_orders":305,"awaiting_pickup":10,"system_security_tenths":-10,"docked":false,
                "hold_m3":1_000_000,"skills":1000,"local_material_bids":99999,"shield_percent":100,
                "armor_percent":100,"risk_tolerance":9}),
        };
        let s = settings::Settings::default();
        assert!(!request(&q, "gpt-6.1-terra", Tariff::for_model(&s)?)?.is_empty());
        Ok(())
    }
    #[test]
    fn request_has_no_tools_and_disabled_mode_never_opens_a_key() -> Result<()> {
        let s = settings::Settings::default();
        let i = Installed::default();
        assert!(Advisor::start(&i, &Arc::new(Desk::new(&s))).0.is_none());
        let q = Question {
            allowed: vec![Career::Hunter, Career::Miner],
            context: json!({"isk":1500}),
        };
        let body: Value = serde_json::from_slice(&request(&q, &s.model, Tariff::for_model(&s)?)?)?;
        assert!(body.get("tools").is_none());
        assert_eq!(body["store"], false);
        assert_eq!(body["reasoning"]["effort"], "none");
        assert_eq!(
            body["text"]["format"]["schema"]["properties"]["goal"]["enum"],
            json!(["Bounty hunter", "Miner"])
        );
        Ok(())
    }
}
