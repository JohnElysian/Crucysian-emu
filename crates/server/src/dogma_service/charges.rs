//! Derive new-ship charge parameters only from evaluated world state.
use super::{DogmaAttributeMetadata, DogmaWorld};
use crate::dogma_static::DogmaStaticCatalog;
use anyhow::{Result, ensure};
use crucysian_storage::dogma::{
    DockedDogmaSnapshot,
    charges::{ChargeSnapshot, ChargeSpec, PassiveEffectKey},
};

pub fn prepare_rookie_charge_specs(
    snapshot: &DockedDogmaSnapshot,
    dogma: &DogmaStaticCatalog,
    metadata: &DogmaAttributeMetadata,
    world: &DogmaWorld,
) -> Result<Vec<ChargeSpec>> {
    ensure!(
        snapshot.rookie_policy_version == 1,
        "unsupported rookie charge state"
    );
    let definitions = metadata.recharge_definitions()?;
    let expected = [(18, 482, 55), (264, 263, 479)];
    ensure!(
        definitions.len() == expected.len()
            && definitions.iter().zip(expected).all(|(d, e)| (
                d.charge_attribute,
                d.capacity_attribute,
                d.recharge_attribute
            ) == e),
        "unsupported recharge definitions"
    );
    let ship = snapshot.profile.ship_item_id;
    let type_id = u32::try_from(snapshot.ship.item.type_id)?;
    let mut result = Vec::with_capacity(definitions.len());
    for definition in definitions {
        ensure!(
            dogma
                .type_override(type_id, definition.capacity_attribute)?
                .is_some()
                && dogma
                    .type_override(type_id, definition.recharge_attribute)?
                    .is_some(),
            "rookie charge parameter type facts unavailable"
        );
        let capacity = world.attribute(ship, definition.capacity_attribute)?;
        let recharge_millis = world.attribute(ship, definition.recharge_attribute)?;
        ensure!(
            capacity.is_finite()
                && capacity >= 0.0
                && recharge_millis.is_finite()
                && recharge_millis > 0.0,
            "invalid evaluated rookie charge parameters"
        );
        result.push(ChargeSpec {
            charge_attribute: definition.charge_attribute,
            capacity_attribute: definition.capacity_attribute,
            recharge_attribute: definition.recharge_attribute,
            capacity,
            recharge_millis,
        });
    }
    Ok(result)
}

/// An independently read charge projection is usable only at the same data
/// revision and only when stored parameters match the evaluated source state.
/// A later publication fence must still protect that revision until reply.
pub fn verify_charge_snapshot(
    snapshot: &DockedDogmaSnapshot,
    actual: &ChargeSnapshot,
    expected: &[ChargeSpec],
    expected_passives: &[PassiveEffectKey],
) -> Result<()> {
    actual.require_matching_revision(&snapshot.profile)?;
    ensure!(
        actual.samples.len() == expected.len(),
        "charge set differs from evaluated definitions"
    );
    for (stored, computed) in actual.samples.iter().zip(expected) {
        ensure!(
            stored.spec.charge_attribute == computed.charge_attribute
                && stored.spec.capacity_attribute == computed.capacity_attribute
                && stored.spec.recharge_attribute == computed.recharge_attribute
                && stored.spec.capacity.to_bits() == computed.capacity.to_bits()
                && stored.spec.recharge_millis.to_bits() == computed.recharge_millis.to_bits(),
            "charge parameters need transactional settlement"
        );
    }
    ensure!(
        actual.passive_effects.len() == expected_passives.len()
            && actual
                .passive_effects
                .iter()
                .zip(expected_passives)
                .all(|(stored, expected)| stored.key == *expected),
        "stored passive effects differ from evaluated authority"
    );
    Ok(())
}
