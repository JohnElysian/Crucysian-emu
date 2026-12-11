//! Combat refusals as the client's own messages: one place maps
//! each refusal to its message key and decoded parameters, so codes and arguments
//! stay with their evidence. Keys and parameter names are read from the target's
//! message table (`Client/bulkdata/1000001.cache2`, key -> bodyID) and the bodies
//! from `resLocalization.stuff`:
//! * `TargetCantValidate` (body 258753), `DeniedTargetSelf` (259497),
//!   `CantTargetWhileJumping` (260081), `TargetingSystemsNotInstalled` (258755): no
//!   parameters;
//! * `DeniedTargetingAttemptFailed` (259683): `{[item]target.name}`, a bare type ID;
//! * `DeniedTargetSelfWarping` (259660), `DeniedTargetOtherWarping` (259635):
//!   `{targetName}`;
//! * `TargetOutOfRangeFar` (258860): `{targetname}`;
//! * `TargetingSystemsBeingJammed` (258886): `{targetname}`;
//! * `TargetingSystemsAlreadyFullyUtilized` (258868),
//!   `TargetingAptitudeAlreadyFullyUtilized` (258864): `{[numeric]limit}`.
//!
//!
//! Activation, bodies decoded the same way:
//! * `ModuleNotOnline` (259429) `{[item]module.name}`, `CantActivateReloadingModule`
//!   (260126) `{[item]moduleTypeID.name}`, `EffectStillActive` (259651)
//!   `{[item]moduleTypeID.name} ... {[timeinterval]timeLeft} ... {[timeinterval]duration}`:
//!   an `[item]` token takes a bare type ID, a `[timeinterval]` one 100 ns units;
//! * `EffectAlreadyActive2` (256802) `{modulename}` (the client raises it itself
//!   with `(TYPEID, typeID)`, 00260:378), `EffectNotActivatible` (258369)
//!   `{moduleName}`, `NoCharges` (259200) `{launcher}`;
//! * `ModuleReactivationDelayed2` (258059) `{item} ... {[timeinterval]delay}`;
//! * `NotEnoughEnergy` (259233) `{effectname} ... {[numeric]need} ... {[numeric]got}`;
//!   which reference TQ sent as `effectname` is not in the client: the module's type
//!   (reconstruction);
//! * `CantActivateLinkedModuleOffline` (257565), `DeniedActivateInWarp` (259597),
//!   `DeniedActivateInJump` (259489): no parameters.
//!
//! Targeted effects:
//! * `DeniedActivateTargetNotPresent` (259492): no parameters;
//! * `TargetNoLongerPresent` (258855) `{[item]moduleID.name} ... {[item]targetID.name}`;
//! * `TargetNotLocked2` (264195) `{[item]moduleID.name} ... {targetName}`;
//! * `TargetTooFar` (258863) `{targetname} ... {[item]module.name} ...
//!   {[numeric]distance}`, the distance it must be within;
//! * `CannotActivateOnThat` (260194) `{[item]toolTypeID} ... {[item]targetTypeID}`;
//! * `CrystalDestroyed` (259684) `{[item]module.name} ... {[item]type.name}`.
//!
//! Plain name tokens take a localization reference, formatted by the client's
//! `fmtMapping` (00682:173-193): a pilot as `(UE_OWNERID, characterID)`, anything
//! else as `(UE_TYPEID, typeID)`.
use super::activation::ActivationRefusal;
use super::targeting::{TargetName, TargetRefusal};
use crate::service_registry::ServiceReply;
use anyhow::Result;
use crucysian_protocol::exceptions::{
    MessageParam, MessageParams, PublicError, UserError, UserErrorArgs, UserErrorCode,
};

fn name(target: TargetName) -> MessageParam {
    match target {
        TargetName::Pilot(character) => MessageParam::Owner(character),
        TargetName::Type(type_id) => MessageParam::Type(type_id),
    }
}
/// The reply a refused or failed lock gets.
pub(crate) fn target_refusal(refusal: TargetRefusal) -> Result<ServiceReply> {
    let (key, fields): (&'static str, Vec<(&'static str, MessageParam)>) = match refusal {
        TargetRefusal::CantValidate => ("TargetCantValidate", vec![]),
        TargetRefusal::SelfTarget => ("DeniedTargetSelf", vec![]),
        // Which key TQ raised for a celestial is not in the client (it refuses them
        // itself, 00964:798-812); this is the generic lock failure that names the
        // target (reconstruction).
        TargetRefusal::Celestial(type_id) => ("DeniedTargetingAttemptFailed", vec![("target", MessageParam::Int(i64::from(type_id)))]),
        TargetRefusal::SelfWarping(target) => ("DeniedTargetSelfWarping", vec![("targetName", name(target))]),
        TargetRefusal::OtherWarping(target) => ("DeniedTargetOtherWarping", vec![("targetName", name(target))]),
        TargetRefusal::Jumping => ("CantTargetWhileJumping", vec![]),
        TargetRefusal::NotInstalled => ("TargetingSystemsNotInstalled", vec![]),
        TargetRefusal::ShipLimit(limit) => ("TargetingSystemsAlreadyFullyUtilized", vec![("limit", MessageParam::Int(i64::from(limit)))]),
        TargetRefusal::SkillLimit(limit) => ("TargetingAptitudeAlreadyFullyUtilized", vec![("limit", MessageParam::Int(i64::from(limit)))]),
        TargetRefusal::OutOfRange(target) => ("TargetOutOfRangeFar", vec![("targetname", name(target))]),
        TargetRefusal::Jammed(target) => ("TargetingSystemsBeingJammed", vec![("targetname", name(target))]),
        TargetRefusal::Refused(key) => (key, vec![]),
        TargetRefusal::Duplicate => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
    };
    let args = if fields.is_empty() { UserErrorArgs::None } else { UserErrorArgs::Params(MessageParams::new(&fields)?) };
    Ok(ServiceReply::user_error(UserError::new(UserErrorCode::Named(key), args)?))
}

/// An activation refusal's message key and parameters (None: a protocol refusal,
/// which has no message). The same pair is a stopped cycle's `error`
/// (`OnGodmaShipEffect`, 00300:1522-1534).
pub(crate) fn activation_message(refusal: ActivationRefusal) -> Result<Option<(&'static str, MessageParams)>> {
    use ActivationRefusal as R;
    let item = |type_id: u32| MessageParam::Int(i64::from(type_id));
    let (key, fields): (&'static str, Vec<(&'static str, MessageParam)>) = match refusal {
        R::Invalid => return Ok(None),
        R::NotOnline { module_type } => ("ModuleNotOnline", vec![("module", item(module_type))]),
        R::BankOffline => ("CantActivateLinkedModuleOffline", vec![]),
        R::Reloading { module_type } => ("CantActivateReloadingModule", vec![("moduleTypeID", item(module_type))]),
        R::AlreadyActive { module_type } => ("EffectAlreadyActive2", vec![("modulename", MessageParam::Type(module_type))]),
        R::NotActivatible { module_type } => ("EffectNotActivatible", vec![("moduleName", MessageParam::Type(module_type))]),
        R::Delayed { module_type, delay } => {
            ("ModuleReactivationDelayed2", vec![("item", MessageParam::Type(module_type)), ("delay", MessageParam::Int(delay))])
        }
        R::InWarp => ("DeniedActivateInWarp", vec![]),
        R::Jumping => ("DeniedActivateInJump", vec![]),
        R::NoCharges { module_type } => ("NoCharges", vec![("launcher", MessageParam::Type(module_type))]),
        R::CargoFull { unit_volume, free_volume } => (
            "NotEnoughCargoSpace",
            vec![("volume", MessageParam::float(unit_volume)), ("available", MessageParam::float(free_volume))],
        ),
        R::NotEnoughEnergy { module_type, need, got } => (
            "NotEnoughEnergy",
            vec![("effectname", MessageParam::Type(module_type)), ("need", MessageParam::float(need)), ("got", MessageParam::float(got))],
        ),
        R::StillActive { module_type, left, duration } => (
            "EffectStillActive",
            vec![("moduleTypeID", item(module_type)), ("timeLeft", MessageParam::Int(left)), ("duration", MessageParam::Int(duration))],
        ),
        R::TargetNotPresent => ("DeniedActivateTargetNotPresent", vec![]),
        R::TargetGone { module_type, target_type } => {
            ("TargetNoLongerPresent", vec![("moduleID", item(module_type)), ("targetID", item(target_type))])
        }
        R::TargetNotLocked { module_type, target } => ("TargetNotLocked2", vec![("moduleID", item(module_type)), ("targetName", name(target))]),
        R::TargetTooFar { module_type, target, reach } => (
            "TargetTooFar",
            vec![("targetname", name(target)), ("module", item(module_type)), ("distance", MessageParam::float(reach))],
        ),
        R::CannotActivateOn { module_type, target_type } => {
            ("CannotActivateOnThat", vec![("toolTypeID", item(module_type)), ("targetTypeID", item(target_type))])
        }
        R::Refused(key) => (key, vec![]),
        R::CloakModuleActive { module_type } => ("CantCloakModuleActive", vec![("module", MessageParam::Type(module_type))]),
        R::CloakProximity { distance, other } => {
            ("CantCloakProximity", vec![("distance", MessageParam::float(distance)), ("item", MessageParam::Type(other))])
        }
        R::Interference { module_type, distance } => (
            "SmartBombFailsDueToInterference",
            vec![("item", MessageParam::Type(module_type)), ("distance", MessageParam::float(distance))],
        ),
        R::CloakHit { module_type } => ("AreaModuleDeactivatedCloakHit", vec![("item", MessageParam::Type(module_type))]),
        R::Thermodynamics { level } => ("DontHaveThermoDynamicsSkill", vec![("skillLevel", MessageParam::Int(i64::from(level)))]),
        R::Module { key, module_type } => (key, vec![("moduleName", MessageParam::Type(module_type))]),
        R::NoPaste { type_id } => ("NotEnoughRepairMaterialToFinishAllRepairs", vec![("typeName", MessageParam::Type(type_id))]),
        R::CannotTow { key, module_type } => (key, vec![("module", item(module_type))]),
        R::CrystalDestroyed { module_type, crystal_type } => ("CrystalDestroyed", vec![("module", item(module_type)), ("type", item(crystal_type))]),
    };
    Ok(Some((key, MessageParams::new(&fields)?)))
}
/// The reply a refused Activate or Deactivate gets.
pub(crate) fn activation_refusal(refusal: ActivationRefusal) -> Result<ServiceReply> {
    let Some((key, params)) = activation_message(refusal)? else {
        return Ok(ServiceReply::public_error(PublicError::BadRequest));
    };
    let args = if params.fields().is_empty() { UserErrorArgs::None } else { UserErrorArgs::Params(params) };
    Ok(ServiceReply::user_error(UserError::new(UserErrorCode::Named(key), args)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_registry::ReplyBody;

    fn error(refusal: TargetRefusal) -> UserError {
        match target_refusal(refusal).unwrap().body {
            ReplyBody::UserError(error) => error,
            _ => panic!("not a user error"),
        }
    }

    #[test]
    fn refusals_carry_their_keys_and_parameters() {
        let expect = |key, fields: &[(&'static str, MessageParam)]| {
            let args = if fields.is_empty() { UserErrorArgs::None } else { UserErrorArgs::Params(MessageParams::new(fields).unwrap()) };
            UserError::new(UserErrorCode::Named(key), args).unwrap()
        };
        let far = error(TargetRefusal::OutOfRange(TargetName::Pilot(90_000_001)));
        assert_eq!(far, expect("TargetOutOfRangeFar", &[("targetname", MessageParam::Owner(90_000_001))]));
        let full = error(TargetRefusal::ShipLimit(4));
        assert_eq!(full, expect("TargetingSystemsAlreadyFullyUtilized", &[("limit", MessageParam::Int(4))]));
        assert_eq!(error(TargetRefusal::CantValidate), expect("TargetCantValidate", &[]));
        let warping = error(TargetRefusal::OtherWarping(TargetName::Type(587)));
        assert_eq!(warping, expect("DeniedTargetOtherWarping", &[("targetName", MessageParam::Type(587))]));
        let jammed = error(TargetRefusal::Jammed(TargetName::Type(587)));
        assert_eq!(jammed, expect("TargetingSystemsBeingJammed", &[("targetname", MessageParam::Type(587))]));
        let sun = error(TargetRefusal::Celestial(6));
        assert_eq!(sun, expect("DeniedTargetingAttemptFailed", &[("target", MessageParam::Int(6))]));
    }

    #[test]
    fn activation_refusals_carry_their_keys_and_parameters() {
        let activation = |refusal| match activation_refusal(refusal).unwrap().body {
            ReplyBody::UserError(error) => error,
            _ => panic!("not a user error"),
        };
        let expect = |key, fields: &[(&'static str, MessageParam)]| {
            let args = if fields.is_empty() { UserErrorArgs::None } else { UserErrorArgs::Params(MessageParams::new(fields).unwrap()) };
            UserError::new(UserErrorCode::Named(key), args).unwrap()
        };
        let energy = activation(ActivationRefusal::NotEnoughEnergy { module_type: 3841, need: 40.0, got: 12.5 });
        let fields = [("effectname", MessageParam::Type(3841)), ("need", MessageParam::float(40.0)), ("got", MessageParam::float(12.5))];
        assert_eq!(energy, expect("NotEnoughEnergy", &fields));
        let offline = activation(ActivationRefusal::NotOnline { module_type: 3841 });
        assert_eq!(offline, expect("ModuleNotOnline", &[("module", MessageParam::Int(3841))]));
        assert_eq!(activation(ActivationRefusal::BankOffline), expect("CantActivateLinkedModuleOffline", &[]));
        let active = activation(ActivationRefusal::AlreadyActive { module_type: 462 });
        assert_eq!(active, expect("EffectAlreadyActive2", &[("modulename", MessageParam::Type(462))]));
        let still = activation(ActivationRefusal::StillActive { module_type: 462, left: 25_000_000, duration: 50_000_000 });
        let fields = [("moduleTypeID", MessageParam::Int(462)), ("timeLeft", MessageParam::Int(25_000_000)), ("duration", MessageParam::Int(50_000_000))];
        assert_eq!(still, expect("EffectStillActive", &fields));
        // Targeted effects: `[item]` tokens take bare type IDs.
        let unlocked = activation(ActivationRefusal::TargetNotLocked { module_type: 3057, target: TargetName::Pilot(90_000_002) });
        assert_eq!(unlocked, expect("TargetNotLocked2", &[("moduleID", MessageParam::Int(3057)), ("targetName", MessageParam::Owner(90_000_002))]));
        let far = activation(ActivationRefusal::TargetTooFar { module_type: 3057, target: TargetName::Type(587), reach: 15_000.0 });
        let fields = [("targetname", MessageParam::Type(587)), ("module", MessageParam::Int(3057)), ("distance", MessageParam::float(15_000.0))];
        assert_eq!(far, expect("TargetTooFar", &fields));
        let gone = activation(ActivationRefusal::TargetGone { module_type: 3057, target_type: 587 });
        assert_eq!(gone, expect("TargetNoLongerPresent", &[("moduleID", MessageParam::Int(3057)), ("targetID", MessageParam::Int(587))]));
        let station = activation(ActivationRefusal::CannotActivateOn { module_type: 3057, target_type: 1529 });
        assert_eq!(station, expect("CannotActivateOnThat", &[("toolTypeID", MessageParam::Int(3057)), ("targetTypeID", MessageParam::Int(1529))]));
        let crystal = activation(ActivationRefusal::CrystalDestroyed { module_type: 3057, crystal_type: 246 });
        assert_eq!(crystal, expect("CrystalDestroyed", &[("module", MessageParam::Int(3057)), ("type", MessageParam::Int(246))]));
        assert!(matches!(activation_refusal(ActivationRefusal::Invalid).unwrap().body, ReplyBody::PublicError(_)));
    }
}
