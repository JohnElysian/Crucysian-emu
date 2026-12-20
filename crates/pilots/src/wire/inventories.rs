//! Reuse the current pilot's own inventory objects, never their contents.
//! Ship, station and character changes discard both references. A wreck
//! requires a new reachability check on every visit.
use super::*;
use crate::inventory::Container;

#[derive(Default)]
pub(super) struct Personal {
    hangar: Option<Handle>,
    ship: Option<Handle>,
    generation: u64,
}
impl Personal {
    fn slot(&mut self, container: Container) -> Option<&mut Option<Handle>> {
        match container {
            Container::Hangar => Some(&mut self.hangar),
            Container::Ship => Some(&mut self.ship),
            Container::Wreck(_) => None,
        }
    }
    pub(super) fn invalidate(&mut self, release: &mut Vec<Handle>) {
        self.generation = self.generation.wrapping_add(1);
        release.extend(self.hangar.take());
        release.extend(self.ship.take());
    }
    fn finish(
        &mut self,
        container: Container,
        generation: u64,
        opened: Handle,
        ok: bool,
        release: &mut Vec<Handle>,
    ) {
        // The current handle is outside the cache for the duration of the
        // call. An asynchronous session change must release it exactly once.
        if ok
            && generation == self.generation
            && let Some(slot) = self.slot(container)
        {
            *slot = Some(opened);
        } else {
            release.push(opened);
        }
    }
}

fn request(container: Container, ship: i64) -> (&'static str, Vec<Arg>) {
    match container {
        Container::Hangar => ("GetInventory", vec![I(10004), Nil]),
        Container::Ship => ("GetInventoryFromId", vec![I(ship), I(0)]),
        Container::Wreck(id) => ("GetInventoryFromId", vec![I(id), I(0)]),
    }
}

impl Client {
    async fn open_inventory(&mut self, container: Container, generation: u64) -> Result<Handle> {
        if let Some(h) = self.inventories.slot(container).and_then(Option::take) {
            return Ok(h);
        }
        let (name, args) = request(container, self.session.ship);
        let broker = "invbroker";
        if self.bound.contains_key(broker) || matches!(container, Container::Wreck(_)) {
            let result = self.bound(broker, name, args).await?;
            return result.handle(result.root());
        }
        // Bind the broker and ask for the initial personal inventory in
        // the same round trip, as supported by the existing inventory service.
        let place = self.session.place();
        self.service(broker, "MachoResolveObject", vec![place.clone(), I(0)])
            .await?;
        ensure!(
            generation == self.inventories.generation,
            "Inventory location changed"
        );
        let first = Tuple(vec![tag(name), Tuple(args), Dict(vec![])]);
        let reply = self
            .service(broker, "MachoBindObject", vec![place, first])
            .await?;
        let manager = reply.handle(reply.root().index(0).context("Missing inventory manager")?)?;
        let item = reply.handle(
            reply
                .root()
                .index(1)
                .context("Missing personal inventory")?,
        )?;
        if generation == self.inventories.generation {
            self.bound.insert(broker, manager);
        } else {
            self.release.push(manager);
        }
        Ok(item)
    }

    pub async fn inventory(
        &mut self,
        container: Container,
        method: &'static str,
        args: Vec<Arg>,
        kw: Vec<(&'static str, Arg)>,
    ) -> Result<Reply> {
        let generation = self.inventories.generation;
        let h = self.open_inventory(container, generation).await?;
        if generation != self.inventories.generation {
            self.release.push(h);
            bail!("Inventory location changed");
        }
        let result = self.object(&h, method, args, kw).await;
        self.inventories
            .finish(container, generation, h, result.is_ok(), &mut self.release);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(n: i64) -> Handle {
        Handle {
            id: format!("N=1:{n}").into_bytes(),
            reference: n,
        }
    }
    #[test]
    fn only_the_two_current_personal_objects_are_reused() {
        let mut cache = Personal::default();
        let mut drop = vec![];
        for (i, key) in [Container::Ship, Container::Hangar, Container::Wreck(1)]
            .into_iter()
            .enumerate()
        {
            cache.finish(key, 0, reference(i as i64 + 1), true, &mut drop);
        }
        assert_eq!(drop, [reference(3)]);
        assert!(cache.slot(Container::Wreck(1)).is_none());
        for _ in 0..100 {
            let h = cache.slot(Container::Ship).unwrap().take().unwrap();
            assert_eq!(h, reference(1));
            cache.finish(Container::Ship, 0, h, true, &mut drop);
        }
        cache.invalidate(&mut drop);
        cache.invalidate(&mut drop);
        assert_eq!(drop, [reference(3), reference(2), reference(1)]);
        assert!(cache.hangar.is_none() && cache.ship.is_none());
    }
    #[test]
    fn a_move_or_an_error_during_a_call_discards_the_reference_once() {
        let mut cache = Personal::default();
        let mut drop = vec![];
        cache.finish(Container::Ship, 0, reference(1), true, &mut drop);
        let h = cache.slot(Container::Ship).unwrap().take().unwrap();
        cache.invalidate(&mut drop);
        cache.finish(Container::Ship, 0, h, true, &mut drop);
        cache.finish(Container::Hangar, 1, reference(2), false, &mut drop);
        cache.invalidate(&mut drop);
        assert_eq!(drop, [reference(1), reference(2)]);
    }
    #[test]
    fn inventory_open_uses_the_current_ship_and_never_substitutes_a_wreck() {
        assert!(matches!(
            request(Container::Ship, 78).1.as_slice(),
            [I(78), I(0)]
        ));
        assert!(matches!(
            request(Container::Wreck(33), 78).1.as_slice(),
            [I(33), I(0)]
        ));
        assert!(matches!(
            request(Container::Hangar, 78).1.as_slice(),
            [I(10004), Nil]
        ));
    }
}
